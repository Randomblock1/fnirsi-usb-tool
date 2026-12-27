//! The `log` command: record live measurements to a file or stdout.

use anyhow::{Context, Result};
use fnirsi_protocol::files::{self, Format, Writer};
use fnirsi_protocol::stream::{Downsampler, Totals};
use fnirsi_protocol::{Sample, Transport, ble, usb::UsbDevice};
use owo_colors::OwoColorize;
use std::io::{ErrorKind, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(clap::Args)]
pub struct LogArgs {
    /// Output file path. Format inferred from extension (.csv, .jsonl, .xlsx, .parquet).
    #[arg(long)]
    output: Option<PathBuf>,

    /// Output JSON Lines to stdout (ignored if --output is set).
    #[arg(long)]
    json: bool,

    /// Use Bluetooth LE instead of USB.
    #[arg(long)]
    ble: bool,

    /// Duration to log (e.g. "30s", "5m"). Runs indefinitely if not set.
    #[arg(long, value_parser = humantime::parse_duration)]
    duration: Option<Duration>,

    /// Enable CRC validation on received packets.
    #[arg(long)]
    crc: bool,

    /// Target output sample rate in Hz (e.g. 10, 1). Drops samples to match.
    /// USB native rate is ~100 Hz; BLE native rate is ~10 Hz.
    #[arg(long, value_parser = parse_rate)]
    rate: Option<f64>,

    /// Stop after recording this many samples.
    #[arg(long)]
    max_samples: Option<u64>,
}

fn parse_rate(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(rate) if rate > 0.0 && rate.is_finite() => Ok(rate),
        _ => Err("must be a positive number".to_owned()),
    }
}

pub fn run(args: &LogArgs) -> Result<()> {
    // Reject a bad extension now, but only create (and truncate) the file once
    // there is a device to record from.
    if let Some(path) = &args.output {
        Format::from_path(path)?;
    }
    if args.ble {
        log_ble(args)
    } else {
        log_usb(args)
    }
}

fn log_usb(args: &LogArgs) -> Result<()> {
    let mut device = UsbDevice::connect_first().context("Failed to connect to FNIRSI device")?;
    let info = device.info();
    eprintln!(
        "{} Connected to {} (VID:{:04X} PID:{:04X})",
        "✓".green().bold(),
        info.device_type.to_string().cyan(),
        info.vid,
        info.pid,
    );

    device
        .start_streaming()
        .context("Failed to start streaming")?;
    eprintln!("{} Streaming started", "✓".green().bold());

    let mut recorder = Recorder::start(args, Transport::Usb)?;
    let result = (|| {
        while recorder.is_running() {
            if let Some(packet) = device.next_packet(args.crc)? {
                for sample in &packet {
                    recorder.add(sample)?;
                }
            }
        }
        Ok(())
    })();
    recorder.finish(result)
}

fn log_ble(args: &LogArgs) -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(async {
        eprintln!("{} Scanning for BLE devices...", "●".cyan());
        let devices = ble::scan_devices(Duration::from_secs(5))
            .await
            .context("BLE scan failed")?;
        for device in &devices {
            eprintln!("  Found: {} at {}", device.name.cyan(), device.id.yellow());
        }
        let target = devices.first().context("No FNIRSI BLE devices found")?;

        eprintln!("{} Connecting to {}...", "●".cyan(), target.name.yellow());
        let (mut rx, handle) =
            ble::connect_and_stream(&target.id, Duration::from_secs(3), |status| {
                eprintln!("  {} {status}", "●".cyan());
            })
            .await
            .context("BLE connection failed")?;
        eprintln!("{} BLE streaming started", "✓".green().bold());

        let result = async {
            let mut recorder = Recorder::start(args, Transport::Bluetooth)?;
            let mut result = Ok(());
            while result.is_ok() && recorder.is_running() {
                // Wake up regularly to check for stop conditions.
                match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                    Ok(Some(sample)) => result = recorder.add(&sample),
                    Ok(None) => result = Err(anyhow::anyhow!("Device disconnected")),
                    Err(_timeout) => {}
                }
            }
            recorder.finish(result)
        }
        .await;

        // Let the task disconnect cleanly, or the meter stays unavailable.
        drop(rx);
        let _ = handle.await;
        result
    })
}

enum Output {
    File(Writer),
    /// JSON Lines on stdout.
    Json,
    /// Tab-separated text on stdout.
    Table,
}

/// Applies rate and length limits to a stream and writes what remains.
struct Recorder {
    output: Output,
    transport: Transport,
    downsampler: Downsampler,
    /// Output rate as a fraction of the native rate.
    ratio: f64,
    totals: Totals,
    written: u64,
    max_samples: u64,
    deadline: Option<Instant>,
    /// Set when whatever reads our stdout goes away, e.g. `| head`.
    reader_gone: bool,
}

impl Recorder {
    fn start(args: &LogArgs, transport: Transport) -> Result<Self> {
        let output = match &args.output {
            Some(path) => Output::File(Writer::create(path, Format::from_path(path)?, transport)?),
            None if args.json => Output::Json,
            None => Output::Table,
        };
        let mut recorder = Self {
            output,
            transport,
            downsampler: Downsampler::default(),
            ratio: args.rate.map_or(1.0, |r| r / transport.sample_rate_hz()),
            totals: Totals::default(),
            written: 0,
            max_samples: args.max_samples.unwrap_or(u64::MAX),
            deadline: args.duration.map(|d| Instant::now() + d),
            reader_gone: false,
        };
        if matches!(recorder.output, Output::Table) {
            recorder.print(match transport {
                Transport::Usb => "time_s\tvoltage_V\tcurrent_A\tpower_W\tdp_V\tdn_V\ttemp_C\n",
                Transport::Bluetooth => "time_s\tvoltage_V\tcurrent_A\tpower_W\tdp_V\tdn_V\n",
            })?;
        }
        catch_interrupts();
        Ok(recorder)
    }

    /// Whether to keep going, telling the user why if not.
    fn is_running(&self) -> bool {
        let reason = if self.written >= self.max_samples {
            "Max samples reached"
        } else if self.deadline.is_some_and(|d| Instant::now() >= d) {
            "Duration elapsed"
        } else if INTERRUPTED.load(Ordering::Relaxed) {
            "Interrupted"
        } else {
            return !self.reader_gone;
        };
        eprintln!("{} {reason}, stopping.", "●".yellow());
        false
    }

    fn add(&mut self, sample: &Sample) -> Result<()> {
        if self.written >= self.max_samples {
            return Ok(()); // the rest of the packet that reached the limit
        }
        self.totals.add(sample);
        if !self.downsampler.keep(self.ratio) {
            return Ok(());
        }
        self.written += 1;

        let line = match &mut self.output {
            Output::File(writer) => return writer.write(sample),
            Output::Json => {
                let mut line = Vec::new();
                files::write_json_line(&mut line, sample, self.transport)?;
                String::from_utf8(line)?
            }
            Output::Table => table_row(sample, self.transport),
        };
        self.print(&line)
    }

    fn print(&mut self, text: &str) -> Result<()> {
        match std::io::stdout().write_all(text.as_bytes()) {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => self.reader_gone = true,
            result => result?,
        }
        Ok(())
    }

    /// Complete the output and print a summary. Runs even if recording failed,
    /// so that unplugging the meter doesn't cost the data recorded so far.
    fn finish(self, result: Result<()>) -> Result<()> {
        let finished = match self.output {
            Output::File(writer) => writer.finish().context("Failed to complete the file"),
            Output::Json | Output::Table => Ok(()),
        };
        eprintln!(
            "{} Energy: {:.4} Wh  |  Capacity: {:.2} mAh",
            "●".cyan().bold(),
            self.totals.energy_wh(),
            self.totals.capacity_mah(),
        );
        match (result, finished) {
            (Err(e), Err(file_error)) => Err(e.context(format!("{file_error:#}"))),
            (result, finished) => result.and(finished),
        }
    }
}

fn table_row(s: &Sample, transport: Transport) -> String {
    let time_s = s.timestamp_ms as f64 / 1000.0;
    let common = format!(
        "{time_s:.3}\t{:.5}\t{:.5}\t{:.5}\t{:.3}\t{:.3}",
        s.voltage_v, s.current_a, s.power_w, s.dp_v, s.dn_v
    );
    match transport {
        Transport::Usb => format!("{common}\t{:.1}\n", s.temp_c),
        Transport::Bluetooth => format!("{common}\n"),
    }
}

/// Set once Ctrl-C has been pressed.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// From now on, make Ctrl-C set [`INTERRUPTED`] instead of ending the process.
fn catch_interrupts() {
    std::thread::spawn(|| {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        if rt.block_on(tokio::signal::ctrl_c()).is_ok() {
            INTERRUPTED.store(true, Ordering::Relaxed);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(args: &LogArgs, n: u64) -> Recorder {
        let mut recorder = Recorder::start(args, Transport::Usb).unwrap();
        for i in 0..n {
            let sample = Sample {
                timestamp_ms: i * 10,
                current_a: 3.6,
                power_w: 36.0,
                ..Sample::default()
            };
            recorder.add(&sample).unwrap();
        }
        recorder
    }

    fn args(name: &str) -> LogArgs {
        let name = format!("fnirsi-cli-{}-{name}.xlsx", std::process::id());
        LogArgs {
            output: Some(std::env::temp_dir().join(name)),
            json: false,
            ble: false,
            duration: None,
            crc: false,
            rate: None,
            max_samples: None,
        }
    }

    #[test]
    fn a_failed_recording_still_produces_a_complete_file() {
        let args = args("failed");
        let recorder = record(&args, 101);
        assert!((recorder.totals.capacity_mah() - 1.0).abs() < 1e-5);
        assert!((recorder.totals.energy_wh() - 0.01).abs() < 1e-7);

        let result = recorder.finish(Err(anyhow::anyhow!("unplugged")));
        assert_eq!(result.unwrap_err().to_string(), "unplugged");
        let path = args.output.unwrap();
        assert_eq!(files::read(&path).unwrap().len(), 101);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rate_and_max_samples_limit_what_is_written() {
        let mut args = args("limited");
        args.rate = Some(10.0);
        args.max_samples = Some(5);
        let recorder = record(&args, 1000);
        assert!(!recorder.is_running());
        recorder.finish(Ok(())).unwrap();

        let path = args.output.unwrap();
        let times: Vec<_> = files::read(&path)
            .unwrap()
            .iter()
            .map(|s| s.timestamp_ms)
            .collect();
        assert_eq!(times, [0, 100, 200, 300, 400]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rates_must_be_positive() {
        assert!(parse_rate("0.5").is_ok());
        for bad in ["0", "-1", "nan", "inf", "fast"] {
            assert!(parse_rate(bad).is_err(), "{bad}");
        }
    }
}
