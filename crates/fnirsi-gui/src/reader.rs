//! Background threads that stream samples from a device to the GUI.

use anyhow::{Context, Result, anyhow};
use fnirsi_protocol::{DeviceInfo, DeviceType, Sample, Transport, ble, usb::UsbDevice};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::watch;

/// Messages sent from the reader thread to the GUI.
pub enum Message {
    Status(String),
    Connected(DeviceInfo),
    Sample(Sample),
    /// The stream ended, because of an error unless we asked for it. Always the
    /// last message.
    Stopped(Result<()>),
}

/// A running or starting stream. Dropping it tells the thread to stop.
pub struct Stream {
    pub messages: Receiver<Message>,
    _stop: watch::Sender<()>,
}

/// Start streaming from the first device found.
///
/// `previous` is the last thread started. It might still be disconnecting, so
/// the new one waits for it before touching the device.
pub fn start(
    transport: Transport,
    validate_crc: bool,
    previous: Option<JoinHandle<()>>,
) -> (Stream, JoinHandle<()>) {
    let (tx, messages) = mpsc::channel();
    let (stop_tx, stop) = watch::channel(());
    let thread = std::thread::spawn(move || {
        if let Some(previous) = previous {
            let _ = previous.join();
        }
        let result = match transport {
            Transport::Usb => stream_usb(&tx, &stop, validate_crc),
            Transport::Bluetooth => tokio::runtime::Runtime::new()
                .context("Failed to create tokio runtime")
                .and_then(|rt| rt.block_on(stream_bluetooth(&tx, stop))),
        };
        let _ = tx.send(Message::Stopped(result));
    });
    let stream = Stream {
        messages,
        _stop: stop_tx,
    };
    (stream, thread)
}

fn stream_usb(tx: &Sender<Message>, stop: &watch::Receiver<()>, validate_crc: bool) -> Result<()> {
    let is_stopped = || stop.has_changed().is_err(); // i.e. the sender is gone
    if is_stopped() {
        return Ok(());
    }

    let mut device = UsbDevice::connect_first().context("Connect failed")?;
    let _ = tx.send(Message::Connected(device.info().clone()));
    device.start_streaming().context("Streaming failed")?;
    while !is_stopped() {
        for sample in device.next_packet(validate_crc)?.into_iter().flatten() {
            let _ = tx.send(Message::Sample(sample));
        }
    }
    Ok(())
}

async fn stream_bluetooth(tx: &Sender<Message>, mut stop: watch::Receiver<()>) -> Result<()> {
    let status = |status: &str| {
        let _ = tx.send(Message::Status(status.to_owned()));
    };

    status("Scanning for Bluetooth devices (5s)...");
    let devices = tokio::select! {
        devices = ble::scan_devices(Duration::from_secs(5)) => devices.context("BLE Scan Error")?,
        _ = stop.changed() => return Ok(()),
    };
    let device = devices
        .into_iter()
        .next()
        .context("No FNIRSI BLE devices found. Try again")?;

    // Not cancelled by `stop`: abandoning a half-open connection would leave the
    // meter connected and unavailable.
    status(&format!("Connecting to {}...", device.name));
    let (mut samples, task) = ble::connect_and_stream(&device.id, Duration::from_secs(2), status)
        .await
        .context("BLE Connect Error")?;
    let _ = tx.send(Message::Connected(DeviceInfo {
        device_type: DeviceType::Fnb58, // Treat all BLE devices generically
        vid: 0,
        pid: 0,
        manufacturer: None,
        product: Some(device.name),
        serial: None,
        path: None,
    }));

    let result = loop {
        tokio::select! {
            sample = samples.recv() => match sample {
                Some(sample) => { let _ = tx.send(Message::Sample(sample)); }
                None => break Err(anyhow!("Device disconnected")),
            },
            _ = stop.changed() => break Ok(()),
        }
    };
    drop(samples);
    let _ = task.await;
    result
}

/// A stream fed by hand.
#[cfg(test)]
pub fn test_stream() -> (Sender<Message>, Stream) {
    let (tx, messages) = mpsc::channel();
    let (stop, _) = watch::channel(());
    let stream = Stream {
        messages,
        _stop: stop,
    };
    (tx, stream)
}
