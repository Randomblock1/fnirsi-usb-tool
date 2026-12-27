//! Parser for `.cfn` recordings.
//!
//! CFN is the binary format the FNIRSI PC software uses for both real-time
//! logs and offline memory dumps. All values are little-endian:
//!
//! - header: sample rate (`f64`, Hz), start current, stop current, and stop
//!   time (`i32` each), channel count (`u16`)
//! - per channel: type (`u16`), color (`u32`), and a flag byte which, if 1, is
//!   followed by the channel's max and min (`f64` each)
//! - point count (`u32`), then per point a time in seconds and one value per
//!   channel (`f64` each)
//!
//! The layout was documented by
//! [usbmeter-utils](https://github.com/didim99/usbmeter-utils).

use crate::sample::Sample;
use anyhow::{Context, Result};
use std::path::Path;

/// Little-endian reader over a byte slice.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (head, rest) = self
            .0
            .split_first_chunk()
            .context("Unexpected end of CFN file")?;
        self.0 = rest;
        Ok(*head)
    }

    fn f64(&mut self) -> Result<f64> {
        self.take().map(f64::from_le_bytes)
    }

    fn u32(&mut self) -> Result<u32> {
        self.take().map(u32::from_le_bytes)
    }

    fn u16(&mut self) -> Result<u16> {
        self.take().map(u16::from_le_bytes)
    }
}

/// Read a `.cfn` file.
pub fn read_cfn(path: &Path) -> Result<Vec<Sample>> {
    parse(&std::fs::read(path).context("Failed to read CFN file")?)
}

fn parse(data: &[u8]) -> Result<Vec<Sample>> {
    let mut r = Reader(data);

    let _sample_rate = r.f64()?;
    let _start_stop_conditions: [u8; 12] = r.take()?;
    let channel_count = r.u16()?;

    let mut channels = Vec::new();
    for _ in 0..channel_count {
        channels.push(r.u16()?);
        let _color = r.u32()?;
        if r.take()? == [1] {
            let _max_min: [u8; 16] = r.take()?;
        }
    }
    let has_power = channels.contains(&4);

    let point_count = r.u32()? as usize;
    let point_size = 8 * (1 + channels.len());
    // The count comes from the file, so don't trust it for the allocation.
    let mut samples = Vec::with_capacity(point_count.min(r.0.len() / point_size));
    for _ in 0..point_count {
        let mut sample = Sample {
            timestamp_ms: (r.f64()? * 1000.0).round() as u64,
            ..Sample::default()
        };
        for channel in &channels {
            let value = r.f64()? as f32;
            match channel {
                0 => sample.voltage_v = value,
                1 => sample.current_a = value,
                2 => sample.dp_v = value,
                3 => sample.dn_v = value,
                4 => sample.power_w = value,
                // Accumulated capacity (5) and energy (6) are recalculated
                // from the samples.
                _ => {}
            }
        }
        if !has_power {
            sample.power_w = sample.voltage_v * sample.current_a;
        }
        samples.push(sample);
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(channels: &[u16], point_count: u32, values: &[f64]) -> Vec<u8> {
        let mut buf = 100.0_f64.to_le_bytes().to_vec();
        buf.extend([0; 12]);
        buf.extend((channels.len() as u16).to_le_bytes());
        for (i, channel) in channels.iter().enumerate() {
            buf.extend(channel.to_le_bytes());
            buf.extend([0xFF; 4]);
            // Give every other channel min/max bounds.
            if i % 2 == 0 {
                buf.push(1);
                buf.extend([0; 16]);
            } else {
                buf.push(0);
            }
        }
        buf.extend(point_count.to_le_bytes());
        buf.extend(values.iter().flat_map(|v| v.to_le_bytes()));
        buf
    }

    #[test]
    fn reads_channels_in_file_order() {
        // Current before voltage; accumulated energy (6) is skipped.
        let data = file(
            &[1, 0, 6, 2],
            2,
            &[0.0, 2.0, 5.0, 99.0, 0.6, 0.29, 1.0, 9.0, 99.0, 0.7],
        );
        let samples = parse(&data).unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!(
            samples[1],
            Sample {
                timestamp_ms: 290, // 0.29 * 1000 is 289.99… and must not truncate
                voltage_v: 9.0,
                current_a: 1.0,
                power_w: 9.0, // derived, as the file has no power channel
                dp_v: 0.7,
                ..Sample::default()
            }
        );
    }

    #[test]
    fn rejects_truncated_files_without_huge_allocations() {
        assert!(parse(&[]).is_err());
        assert!(parse(&file(&[0], u32::MAX, &[0.0, 5.0])).is_err());
    }
}
