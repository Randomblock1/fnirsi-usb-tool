#![allow(clippy::cast_precision_loss)]

mod log;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use fnirsi_protocol::files::{self, Format};
use fnirsi_protocol::{Transport, ble, dfu, usb::UsbDevice};
use indicatif::{ProgressBar, ProgressStyle};
use owo_colors::OwoColorize;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Parser)]
#[command(name = "fnirsi-cli")]
#[command(about = "FNIRSI USB power meter CLI tool")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List connected FNIRSI devices and show device info.
    Info,

    /// Stream measurement data from the device.
    ///
    /// Output format is inferred from the file extension of --output:
    ///   .csv   → CSV
    ///   .jsonl → JSON Lines
    ///   .xlsx  → Excel Spreadsheet
    ///   .parquet → Parquet (when built with `--features parquet`)
    ///
    /// If --output is not given, tab-separated text is printed to stdout.
    /// Use --json to print JSON Lines to stdout instead.
    Log(log::LogArgs),

    /// Flash firmware to the device (DFU update).
    Flash {
        /// Path to the .ufn firmware file.
        firmware: PathBuf,
    },

    /// Convert a recording to another format.
    ///
    /// Output format is inferred from the file extension of OUTPUT:
    ///   .csv   → CSV
    ///   .jsonl → JSON Lines
    ///   .xlsx  → Excel Spreadsheet
    ///   .parquet → Parquet (when built with `--features parquet`)
    Convert {
        /// Input file path (.cfn, .csv, .jsonl, .xlsx, .parquet).
        input: PathBuf,

        /// Output file path (.csv, .jsonl, .xlsx, .parquet).
        output: PathBuf,
    },
}

fn main() -> Result<()> {
    // Log to stderr: stdout carries measurement data that people pipe elsewhere.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("fnirsi=info".parse().unwrap()),
        )
        .init();

    match Cli::parse().command {
        Commands::Info => cmd_info(),
        Commands::Log(args) => log::run(&args),
        Commands::Flash { firmware } => cmd_flash(&firmware),
        Commands::Convert { input, output } => cmd_convert(&input, &output),
    }
}

fn cmd_info() -> Result<()> {
    println!(
        "{} {}",
        "FNIRSI Device Scanner".bold(),
        "─".repeat(40).dimmed()
    );

    let devices = UsbDevice::list_devices().context("Failed to enumerate USB devices")?;

    if devices.is_empty() {
        println!("{}", "  No FNIRSI devices found via USB.".yellow());
    } else {
        println!("  {} USB device(s) found:\n", devices.len().green().bold());
        for (i, dev) in devices.iter().enumerate() {
            println!(
                "  {}  {} (VID:{} PID:{})",
                format!("[{}]", i + 1).dimmed(),
                dev.device_type.to_string().cyan().bold(),
                format!("{:04X}", dev.vid).yellow(),
                format!("{:04X}", dev.pid).yellow(),
            );
            if let Some(ref mfr) = dev.manufacturer {
                println!("       Manufacturer: {}", mfr.dimmed());
            }
            if let Some(ref prod) = dev.product {
                println!("       Product:      {}", prod.dimmed());
            }
            if let Some(ref ser) = dev.serial {
                println!("       Serial:       {}", ser.dimmed());
            }
            println!();
        }
    }

    // Check for DFU mode devices
    let dfu_devices = UsbDevice::list_dfu_devices().unwrap_or_default();
    if !dfu_devices.is_empty() {
        println!(
            "  {} device(s) in DFU mode:\n",
            dfu_devices.len().yellow().bold()
        );
        for dev in &dfu_devices {
            println!(
                "    {} (VID:{} PID:{})",
                "DFU".red().bold(),
                format!("{:04X}", dev.vid).yellow(),
                format!("{:04X}", dev.pid).yellow(),
            );
        }
    }

    // Scan for BLE devices
    eprintln!("  {} Scanning for Bluetooth LE devices (5s)...", "●".cyan());
    let rt = tokio::runtime::Runtime::new()?;
    let ble_devices = rt
        .block_on(ble::scan_devices(Duration::from_secs(5)))
        .unwrap_or_else(|e| {
            eprintln!("  {}", format!("Bluetooth scan failed: {e}").yellow());
            Vec::new()
        });

    if ble_devices.is_empty() {
        println!("{}", "  No FNIRSI BLE devices found.".yellow());
    } else {
        println!(
            "\n  {} BLE device(s) found:\n",
            ble_devices.len().green().bold()
        );
        for (i, dev) in ble_devices.iter().enumerate() {
            println!(
                "  {}  {} ({})",
                format!("[{}]", i + 1).dimmed(),
                dev.name.cyan().bold(),
                dev.id.yellow(),
            );
        }
    }

    Ok(())
}

/// Flash a `.ufn` firmware file to a device in DFU mode.
fn cmd_flash(firmware_path: &Path) -> Result<()> {
    let firmware = dfu::read_firmware_file(firmware_path).context("Failed to read firmware")?;

    let version = parse_firmware_version(firmware_path).unwrap_or_else(|| {
        eprintln!(
            "{} No version in the file name (expected e.g. Fnb58V1.11.ufn), sending 0.",
            "⚠".yellow()
        );
        0
    });

    eprintln!(
        "{} Loaded firmware: {} ({} bytes, version {})",
        "✓".green().bold(),
        firmware_path.display().cyan(),
        firmware.len().yellow(),
        version.yellow()
    );

    let dfu_dev = dfu::open_device()
        .context("Put the meter into firmware update mode first, then connect it")?;

    let pb = ProgressBar::new(firmware.len() as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})")
            .unwrap()
            .progress_chars("━╸─"),
    );

    dfu::flash_firmware(&dfu_dev, &firmware, version, |written, _total| {
        pb.set_position(written as u64);
    })?;

    pb.finish_with_message("done");
    eprintln!("{} Firmware update complete!", "✓".green().bold());
    eprintln!(
        "{} The device does not automatically restart. Unplug and replug it to boot the new firmware.",
        "ℹ".cyan().bold()
    );

    Ok(())
}

/// Parse the firmware version from a filename like "Fnb58V1.11.ufn".
///
/// Takes the last "V" that is followed by a digit and drops the dot, so "V1.11"
/// → 111 and "V0.68" → 68.
fn parse_firmware_version(path: &Path) -> Option<u16> {
    let stem = path.file_stem()?.to_str()?;
    let version = stem
        .rsplit(['V', 'v'])
        .take(stem.matches(['V', 'v']).count()) // not what precedes the first V
        .find(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))?;
    let digits: String = version
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .filter(|c| *c != '.')
        .collect();
    digits.parse().ok()
}

/// Convert a supported recording file to another structured format.
fn cmd_convert(input: &Path, output: &Path) -> Result<()> {
    let format = Format::from_path(output)?;

    println!(
        "{} {}",
        "FNIRSI Format Converter".bold(),
        "─".repeat(40).dimmed()
    );

    println!("{} Reading input file: {}", "➤".blue(), input.display());
    let samples = files::read(input)?;
    println!("  {} Loaded {} samples", "✓".green(), samples.len());

    println!(
        "{} Writing {} to: {}",
        "➤".blue(),
        format.extension().to_uppercase(),
        output.display()
    );
    files::write(output, format, Transport::Usb, samples)?;

    println!("  {} Success!", "✓".green());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_version_comes_from_the_file_name() {
        let version = |name| parse_firmware_version(Path::new(name));
        assert_eq!(version("Fnb58V1.11.ufn"), Some(111));
        assert_eq!(version("fnb58v0.68.ufn"), Some(68));
        assert_eq!(version("vendor_Fnb58V1.11.ufn"), Some(111));
        assert_eq!(version("Fnb58V1.11 (2).ufn"), Some(111));
        assert_eq!(version("Fnb58V1.11_dev.ufn"), Some(111));
        assert_eq!(version("58.ufn"), None);
        assert_eq!(version("firmware.ufn"), None);
    }
}
