//! Bluetooth Low Energy transport layer.
//!
//! Discovers, connects to, and streams data from BLE-capable FNIRSI devices
//! (currently the FNB58).  Uses `btleplug` for GATT operations and `tokio`
//! for async I/O.
//!
//! The meter sends a stream of frames, `AA <type> <len> <payload> <check>`, that
//! has no relation to notification boundaries: several frames can share one
//! notification, and a frame can be split across two. The check byte's algorithm
//! is unknown, so frames are only validated by structure. Known types:
//!
//! | Type | Length | Payload (little-endian) |
//! |------|--------|-------------------------|
//! | `03` | 14 | device info, sent once |
//! | `04` | 12 | voltage, current, power: `i32` ÷ 10000, about 4/s |
//! | `05` | 7  | unknown |
//! | `06` | 6  | D+ and D−: `u16` ÷ 1000, then 2 unknown bytes, about 9/s |
//! | `07` | 4  | voltage, current: `u16` ÷ 1000, about 9/s |
//! | `08` | 17 | unknown |
//!
//! Frame layout and captures:
//! [fnb58-ble-logger](https://github.com/melnykai/fnb58-ble-logger); type `06`:
//! [OpenFNB58](https://github.com/yeckel/OpenFNB58).

use crate::sample::Sample;
use btleplug::api::{
    Central, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures_util::StreamExt;
use serde::Serialize;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// BLE GATT UUIDs used by FNIRSI devices.
pub mod gatt {
    use btleplug::api::bleuuid::uuid_from_u16;
    use uuid::Uuid;

    /// Notification characteristic — device sends measurement data here.
    pub const NOTIFY_CHAR: Uuid = uuid_from_u16(0xFFE4);

    /// Write characteristic — host sends commands here.
    pub const WRITE_CHAR: Uuid = uuid_from_u16(0xFFE9);
}

/// Errors from BLE operations.
#[derive(Debug, Error)]
pub enum BleError {
    #[error("btleplug error: {0}")]
    Btleplug(#[from] btleplug::Error),
    #[error("no Bluetooth adapter found")]
    NoAdapter,
    #[error("no FNIRSI device found via BLE")]
    DeviceNotFound,
    #[error("characteristic not found: {0}")]
    CharacteristicNotFound(&'static str),
}

/// Information about a BLE-discovered FNIRSI device.
#[derive(Debug, Clone, Serialize)]
pub struct BleDeviceInfo {
    pub name: String,
    /// Platform-specific identifier to connect with. Unlike a MAC address, this
    /// also tells devices apart on macOS, which hides addresses.
    pub id: String,
}

/// BLE initialization commands (4 bytes each, much shorter than the 64-byte
/// USB HID packets).
const BLE_CMD_INIT: [u8; 4] = [0xAA, 0x81, 0x00, 0xF4];
const BLE_CMD_START: [u8; 4] = [0xAA, 0x82, 0x00, 0xA7];

/// First byte of every frame.
const FRAME_START: u8 = 0xAA;
/// Frame type carrying D+ and D−.
const FRAME_DATA_LINES: u8 = 0x06;
/// Frame type carrying voltage and current.
const FRAME_VOLTAGE_CURRENT: u8 = 0x07;

/// Payload length of each known frame type.
const fn payload_len(frame_type: u8) -> Option<usize> {
    match frame_type {
        0x03 => Some(14),
        0x04 => Some(12),
        0x05 => Some(7),
        FRAME_DATA_LINES => Some(6),
        FRAME_VOLTAGE_CURRENT => Some(4),
        0x08 => Some(17),
        _ => None,
    }
}

/// Reassembles frames from notifications and decodes them into samples.
#[derive(Debug, Default)]
pub struct BleDecoder {
    /// Received bytes that don't form a complete frame yet.
    pending: Vec<u8>,
    /// Latest D+ and D− readings, attached to each voltage/current sample.
    data_lines: [f32; 2],
}

impl BleDecoder {
    /// Decode one notification and return the samples it completed, with their
    /// timestamps left at zero.
    pub fn feed(&mut self, notification: &[u8]) -> Vec<Sample> {
        let mut samples = Vec::new();
        self.pending.extend_from_slice(notification);
        let mut rest = self.pending.as_slice();

        while let Some(start) = rest.iter().position(|&b| b == FRAME_START) {
            rest = &rest[start..];
            let &[_, frame_type, len, ref body @ ..] = rest else {
                break; // incomplete header
            };
            let len = usize::from(len);
            // Frames are back to back, so if this one is followed by anything but
            // another start, it was cut off by a lost notification.
            let followed_by_junk = body.get(len + 1).is_some_and(|&b| b != FRAME_START);
            if payload_len(frame_type) != Some(len) || followed_by_junk {
                rest = &rest[1..]; // not a frame start after all
                continue;
            }
            if body.len() <= len {
                break; // payload or check byte still to come
            }

            let reading = |i| f32::from(u16::from_le_bytes([body[i], body[i + 1]])) / 1000.0;
            match frame_type {
                FRAME_DATA_LINES => self.data_lines = [reading(0), reading(2)],
                FRAME_VOLTAGE_CURRENT => {
                    let (voltage_v, current_a) = (reading(0), reading(2));
                    let [dp_v, dn_v] = self.data_lines;
                    samples.push(Sample {
                        voltage_v,
                        current_a,
                        power_w: voltage_v * current_a,
                        dp_v,
                        dn_v,
                        ..Sample::default()
                    });
                }
                _ => {}
            }
            rest = &body[len + 1..];
        }

        // Without a frame start, everything left is garbage.
        let keep = if rest.first() == Some(&FRAME_START) {
            rest.len()
        } else {
            0
        };
        self.pending.drain(..self.pending.len() - keep);
        samples
    }
}

async fn first_adapter() -> Result<Adapter, BleError> {
    let adapters = Manager::new().await?.adapters().await?;
    adapters.into_iter().next().ok_or(BleError::NoAdapter)
}

async fn scan(adapter: &Adapter, duration: Duration) -> Result<(), BleError> {
    adapter.start_scan(ScanFilter::default()).await?;
    tokio::time::sleep(duration).await;
    adapter.stop_scan().await?;
    Ok(())
}

async fn find_by_id(adapter: &Adapter, id: &str) -> Result<Option<Peripheral>, BleError> {
    let peripherals = adapter.peripherals().await?;
    Ok(peripherals.into_iter().find(|p| p.id().to_string() == id))
}

/// Scan for FNIRSI BLE devices.
///
/// Scans for `scan_duration` and returns all devices with "FNB" or "FNIRSI"
/// in their advertised name.
pub async fn scan_devices(scan_duration: Duration) -> Result<Vec<BleDeviceInfo>, BleError> {
    let adapter = first_adapter().await?;
    info!("Starting BLE scan for {scan_duration:?}...");
    scan(&adapter, scan_duration).await?;

    let mut devices = Vec::new();
    for peripheral in adapter.peripherals().await? {
        let properties = peripheral.properties().await?;
        let Some(name) = properties.and_then(|p| p.local_name) else {
            continue;
        };
        let lower = name.to_lowercase();
        if lower.contains("fnb") || lower.contains("fnirsi") {
            let id = peripheral.id().to_string();
            debug!("Found FNIRSI BLE device: {name} ({id})");
            devices.push(BleDeviceInfo { name, id });
        }
    }

    info!("BLE scan complete, found {} device(s)", devices.len());
    Ok(devices)
}

/// Connect to an FNIRSI device over BLE and start receiving samples.
///
/// `id` is a [`BleDeviceInfo::id`]. Returns a channel yielding samples,
/// timestamped relative to the first one, and the task feeding it. Drop the
/// receiver to stop, then await the task to be sure the device disconnected.
pub async fn connect_and_stream(
    id: &str,
    scan_duration: Duration,
    mut on_status: impl FnMut(&str),
) -> Result<(mpsc::Receiver<Sample>, tokio::task::JoinHandle<()>), BleError> {
    let adapter = first_adapter().await?;

    // A preceding `scan_devices` usually leaves the device in the adapter's
    // cache; only scan again if not.
    let mut peripheral = find_by_id(&adapter, id).await?;
    if peripheral.is_none() {
        on_status("Scanning for device...");
        scan(&adapter, scan_duration).await?;
        peripheral = find_by_id(&adapter, id).await?;
    }
    let peripheral = peripheral.ok_or(BleError::DeviceNotFound)?;

    info!("Connecting to BLE device {id}...");
    on_status("Connecting... (takes time)");
    peripheral.connect().await?;

    // From here on the link is up, so every way out has to take it down again.
    let mut notifications = match start_stream(&peripheral, &mut on_status).await {
        Ok(notifications) => notifications,
        Err(e) => {
            disconnect(&peripheral).await;
            return Err(e);
        }
    };
    info!("BLE streaming started");

    let (tx, rx) = mpsc::channel::<Sample>(256);
    let handle = tokio::spawn(async move {
        let mut decoder = BleDecoder::default();
        let mut start = None;
        'stream: loop {
            let notification = tokio::select! {
                notification = notifications.next() => notification,
                () = tx.closed() => break,
            };
            let Some(notification) = notification else {
                break;
            };
            let elapsed = start.get_or_insert_with(Instant::now).elapsed();
            for mut sample in decoder.feed(&notification.value) {
                sample.timestamp_ms = elapsed.as_millis() as u64;
                if tx.send(sample).await.is_err() {
                    break 'stream;
                }
            }
        }
        info!("BLE notification stream ended");
        disconnect(&peripheral).await;
    });

    Ok((rx, handle))
}

type Notifications =
    std::pin::Pin<Box<dyn futures_util::Stream<Item = btleplug::api::ValueNotification> + Send>>;

/// Subscribe to measurements on a connected device and tell it to start.
async fn start_stream(
    peripheral: &Peripheral,
    on_status: &mut impl FnMut(&str),
) -> Result<Notifications, BleError> {
    on_status("Discovering services...");
    peripheral.discover_services().await?;
    let characteristics = peripheral.characteristics();
    let find = |uuid, name| -> Result<&Characteristic, BleError> {
        characteristics
            .iter()
            .find(|c| c.uuid == uuid)
            .ok_or(BleError::CharacteristicNotFound(name))
    };
    let write_char = find(gatt::WRITE_CHAR, "write (FFE9)")?;
    let notify_char = find(gatt::NOTIFY_CHAR, "notify (FFE4)")?;

    on_status("Subscribing to notifications...");
    let notifications = peripheral.notifications().await?;
    peripheral.subscribe(notify_char).await?;

    on_status("Initializing device...");
    for command in [BLE_CMD_INIT, BLE_CMD_START] {
        peripheral
            .write(write_char, &command, WriteType::WithoutResponse)
            .await?;
    }
    Ok(notifications)
}

async fn disconnect(peripheral: &Peripheral) {
    match peripheral.disconnect().await {
        Ok(()) => info!("Disconnected from BLE device"),
        Err(e) => warn!("Error disconnecting BLE: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Consecutive notifications captured from a real FNB58 by
    /// <https://github.com/melnykai/fnb58-ble-logger> (MIT).
    const CAPTURE: [&str; 5] = [
        "aa060610004600010be3aa07042b146e00d1aa040c9dc900001e040000421500008caa0507f67707000133014f",
        "aa060610004600010be3aa07042b146b0024",
        "aa060610004600010be3aa070428146800abaa040c9cc900001e0400004115000025aa05074778070001320168",
        "aa060610004600010be3aa0704281469009aaa0811015c330000b8080000d7020000b9010000a1",
        "aa060610004600010be3aa07042d146600e1",
    ];

    fn capture() -> Vec<u8> {
        let hex: String = CAPTURE.concat();
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn decode<'a>(notifications: impl Iterator<Item = &'a [u8]>) -> Vec<Sample> {
        let mut decoder = BleDecoder::default();
        notifications.flat_map(|n| decoder.feed(n)).collect()
    }

    #[test]
    fn decodes_captured_frames_however_they_are_split() {
        let bytes = capture();
        for chunk in 1..=bytes.len() {
            let samples = decode(bytes.chunks(chunk));
            let readings: Vec<_> = samples.iter().map(|s| (s.voltage_v, s.current_a)).collect();
            assert_eq!(
                readings,
                [
                    (5.163, 0.110),
                    (5.163, 0.107),
                    (5.160, 0.104),
                    (5.160, 0.105),
                    (5.165, 0.102)
                ],
                "chunk size {chunk}"
            );
            for s in &samples {
                assert_eq!((s.dp_v, s.dn_v), (0.016, 0.070));
                assert_eq!(s.power_w.to_bits(), (s.voltage_v * s.current_a).to_bits());
            }
        }
    }

    #[test]
    fn resynchronises_after_garbage() {
        let bytes = capture();
        // Stray bytes, false frame starts, and the tail of a cut-off frame.
        for garbage in [
            &[0x00, 0xFF][..],
            &[0xAA, 0xAA],
            &[0xAA, 0x07, 0x09],
            &bytes[5..14],
        ] {
            let samples = decode([garbage, &bytes].into_iter());
            assert_eq!(samples.len(), 5, "after {garbage:02x?}");
        }
    }

    #[test]
    fn does_not_accumulate_garbage() {
        let mut decoder = BleDecoder::default();
        for _ in 0..1000 {
            assert_eq!(decoder.feed(&[0x55; 20]), []);
            assert_eq!(decoder.feed(&[0xAA; 20]), []);
        }
        assert!(decoder.pending.len() < 32);
    }
}
