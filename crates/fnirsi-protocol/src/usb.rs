//! USB HID transport layer.
//!
//! Wraps `hidapi` to discover, connect to, and stream data from FNIRSI USB
//! power meters.  Handles device enumeration, initialization handshakes,
//! keep-alive signalling, and raw HID report I/O.

use crate::device::{self, DFU_USB_ID, DeviceInfo, DeviceType};
use crate::protocol::{self, PACKET_SIZE, ProtocolError};
use crate::sample::SamplePacket;
use crate::stream::SampleClock;
use hidapi::{HidApi, HidDevice};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{debug, info, warn};

/// Longest [`UsbDevice::next_packet`] blocks waiting for data. Packets arrive
/// every 40 ms; anything longer only delays keep-alives and stop requests.
const READ_TIMEOUT: Duration = Duration::from_millis(100);

/// Errors from USB HID operations.
#[derive(Debug, Error)]
pub enum UsbError {
    #[error("hidapi error: {0}")]
    Hid(#[from] hidapi::HidError),
    #[error("no FNIRSI device found")]
    DeviceNotFound,
    #[error("write failed")]
    WriteFailed,
}

/// A connected FNIRSI meter.
pub struct UsbDevice {
    device: HidDevice,
    info: DeviceInfo,
    is_fnb58_variant: bool,
    keepalive_interval: Duration,
    last_keepalive: Instant,
    clock: SampleClock,
}

impl UsbDevice {
    /// Enumerate all connected FNIRSI devices.
    pub fn list_devices() -> Result<Vec<DeviceInfo>, UsbError> {
        enumerate(device::detect_device_type)
    }

    /// Enumerate devices in DFU mode.
    pub fn list_dfu_devices() -> Result<Vec<DeviceInfo>, UsbError> {
        enumerate(|vid, pid, _| {
            (vid == DFU_USB_ID.vid && pid == DFU_USB_ID.pid).then_some(DeviceType::Fnb58)
        })
    }

    /// Connect to the first available FNIRSI device.
    pub fn connect_first() -> Result<Self, UsbError> {
        let devices = Self::list_devices()?;
        let info = devices.into_iter().next().ok_or(UsbError::DeviceNotFound)?;
        Self::connect_device(info)
    }

    /// Connect to a specific device by its info.
    pub fn connect_device(info: DeviceInfo) -> Result<Self, UsbError> {
        let device = open(&info)?;
        let is_fnb58_variant = device::is_fnb58_variant(info.device_type);
        info!("Connected to {info}");

        Ok(Self {
            device,
            info,
            is_fnb58_variant,
            keepalive_interval: protocol::keepalive_interval(is_fnb58_variant),
            last_keepalive: Instant::now(),
            clock: SampleClock::default(),
        })
    }

    /// Get device info.
    #[must_use]
    pub const fn info(&self) -> &DeviceInfo {
        &self.info
    }

    /// Send the initialization handshake to start data streaming.
    pub fn start_streaming(&mut self) -> Result<(), UsbError> {
        for cmd in &protocol::init_commands(self.is_fnb58_variant) {
            write_report(&self.device, cmd)?;
            // If this delay isn't here, the device will crash
            std::thread::sleep(Duration::from_millis(25));
        }
        self.last_keepalive = Instant::now();
        self.clock = SampleClock::default();
        info!("Streaming started");
        Ok(())
    }

    /// Wait briefly for the next data packet, sending a keep-alive when due.
    ///
    /// Samples are timestamped relative to the start of the stream. Returns
    /// `None` if nothing usable arrived in time, so callers can check for stop
    /// conditions; call it in a loop.
    pub fn next_packet(&mut self, validate_crc: bool) -> Result<Option<SamplePacket>, UsbError> {
        if self.last_keepalive.elapsed() >= self.keepalive_interval {
            write_report(&self.device, &protocol::CMD_KEEPALIVE_AA83)?;
            self.last_keepalive = Instant::now();
            debug!("Keep-alive sent");
        }

        let mut buf = [0u8; PACKET_SIZE];
        if self
            .device
            .read_timeout(&mut buf, READ_TIMEOUT.as_millis() as i32)?
            == 0
        {
            return Ok(None);
        }
        match protocol::decode_data_packet(&buf, validate_crc) {
            Ok(mut packet) => {
                self.clock.stamp(&mut packet, Instant::now());
                Ok(Some(packet))
            }
            Err(ProtocolError::NotDataPacket(_)) => Ok(None),
            Err(e) => {
                warn!("Dropped a packet: {e}");
                self.clock.skip(Instant::now());
                Ok(None)
            }
        }
    }
}

/// List connected HID devices that `classify` recognises by VID, PID, and
/// product string.
fn enumerate(
    classify: impl Fn(u16, u16, Option<&str>) -> Option<DeviceType>,
) -> Result<Vec<DeviceInfo>, UsbError> {
    let api = HidApi::new()?;
    Ok(api
        .device_list()
        .filter_map(|dev| {
            let (vid, pid) = (dev.vendor_id(), dev.product_id());
            Some(DeviceInfo {
                device_type: classify(vid, pid, dev.product_string())?,
                vid,
                pid,
                manufacturer: dev.manufacturer_string().map(str::to_owned),
                product: dev.product_string().map(str::to_owned),
                serial: dev.serial_number().map(str::to_owned),
                path: Some(dev.path().to_owned()),
            })
        })
        .collect())
}

/// Open the HID device an enumeration returned.
pub(crate) fn open(info: &DeviceInfo) -> Result<HidDevice, UsbError> {
    let api = HidApi::new()?;
    Ok(match &info.path {
        Some(path) => api.open_path(path)?,
        None => api.open(info.vid, info.pid)?,
    })
}

/// Write a raw 64-byte HID report to the device.
pub(crate) fn write_report(device: &HidDevice, data: &[u8; PACKET_SIZE]) -> Result<(), UsbError> {
    // Prepend report ID 0x00; hidapi requires this even for devices
    // that don't use numbered reports.
    let mut buf = [0u8; PACKET_SIZE + 1];
    buf[1..].copy_from_slice(data);
    if device.write(&buf)? == 0 {
        return Err(UsbError::WriteFailed);
    }
    Ok(())
}
