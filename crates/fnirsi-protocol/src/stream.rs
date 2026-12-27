//! Building blocks shared by every consumer of a live or recorded stream:
//! timestamping, downsampling, and energy/capacity integration.

use crate::protocol::SAMPLES_PER_PACKET;
use crate::sample::{Sample, SamplePacket};
use std::time::{Duration, Instant};

/// Time between consecutive USB samples (100 Hz).
const USB_SAMPLE_MS: u64 = 10;

/// Silence longer than this is a real gap in the data, not transfer jitter.
const STALL_THRESHOLD: Duration = Duration::from_secs(1);

/// Assigns timestamps to USB packets, which carry none of their own.
///
/// The meter samples at a fixed 100 Hz, so counting samples is steadier than
/// reading the host clock on arrival, where USB jitter would make neighbouring
/// packets overlap. The host clock is only consulted when the stream stalls, so
/// that missing data shows up as a gap instead of silently shortening the
/// recording. Timestamps always increase strictly.
#[derive(Debug, Default)]
pub struct SampleClock {
    next_ms: u64,
    last_arrival: Option<Instant>,
}

impl SampleClock {
    pub fn stamp(&mut self, packet: &mut SamplePacket, arrived: Instant) {
        if let Some(previous) = self.last_arrival {
            let silence = arrived.duration_since(previous);
            if silence > STALL_THRESHOLD {
                let expected = SAMPLES_PER_PACKET as u64 * USB_SAMPLE_MS;
                self.next_ms += silence.as_millis() as u64 - expected;
            }
        }
        self.last_arrival = Some(arrived);
        for sample in packet {
            sample.timestamp_ms = self.next_ms;
            self.next_ms += USB_SAMPLE_MS;
        }
    }
}

/// Thins a stream to a fraction of its native rate.
///
/// Works by credit: each incoming sample earns `ratio` of an output sample.
/// Fractional ratios therefore come out exact on average, and a changed ratio
/// applies immediately.
#[derive(Debug, Clone, Copy)]
pub struct Downsampler {
    credit: f64,
}

impl Default for Downsampler {
    /// Starts with a full credit, so the first sample is always kept.
    fn default() -> Self {
        Self { credit: 1.0 }
    }
}

impl Downsampler {
    /// Whether to keep the next sample, given output rate ÷ input rate.
    /// Ratios above 1 keep every sample.
    pub fn keep(&mut self, ratio: f64) -> bool {
        // Tolerate rounding, e.g. ten credits of 0.1 adding up to just under 1.
        let keep = self.credit >= 1.0 - 1e-9;
        if keep {
            self.credit -= 1.0;
        }
        self.credit += ratio.clamp(0.0, 1.0);
        keep
    }
}

/// Running energy and charge totals, integrated with the trapezoidal rule.
#[derive(Debug, Clone, Copy, Default)]
pub struct Totals {
    watt_seconds: f64,
    amp_seconds: f64,
    previous: Option<Sample>,
}

impl Totals {
    /// Integrate from the previous sample up to this one.
    pub fn add(&mut self, sample: &Sample) {
        if let Some(prev) = self.previous {
            let dt = sample.timestamp_ms.saturating_sub(prev.timestamp_ms) as f64 / 1000.0;
            self.watt_seconds +=
                f64::midpoint(f64::from(sample.power_w), f64::from(prev.power_w)) * dt;
            self.amp_seconds +=
                f64::midpoint(f64::from(sample.current_a), f64::from(prev.current_a)) * dt;
        }
        self.previous = Some(*sample);
    }

    /// Move the starting point of the next step to this sample without
    /// accumulating anything, e.g. while recording is paused.
    pub const fn skip_to(&mut self, sample: &Sample) {
        self.previous = Some(*sample);
    }

    #[must_use]
    pub fn energy_wh(&self) -> f64 {
        self.watt_seconds / 3600.0
    }

    #[must_use]
    pub fn capacity_mah(&self) -> f64 {
        self.amp_seconds / 3.6
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timestamps(clock: &mut SampleClock, arrived: Instant) -> [u64; 4] {
        let mut packet = SamplePacket::default();
        clock.stamp(&mut packet, arrived);
        packet.map(|s| s.timestamp_ms)
    }

    #[test]
    fn clock_ignores_arrival_jitter() {
        let mut clock = SampleClock::default();
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        assert_eq!(timestamps(&mut clock, at(0)), [0, 10, 20, 30]);
        assert_eq!(timestamps(&mut clock, at(15)), [40, 50, 60, 70]);
        assert_eq!(timestamps(&mut clock, at(130)), [80, 90, 100, 110]);
    }

    #[test]
    fn clock_jumps_over_a_stall() {
        let mut clock = SampleClock::default();
        let t0 = Instant::now();
        timestamps(&mut clock, t0);
        let after = timestamps(&mut clock, t0 + Duration::from_secs(5));
        assert_eq!(after, [5000, 5010, 5020, 5030]);
    }

    fn kept(ratio: f64, n: usize) -> Vec<usize> {
        let mut downsampler = Downsampler::default();
        (0..n).filter(|_| downsampler.keep(ratio)).collect()
    }

    #[test]
    fn downsampler_keeps_exactly_one_in_n() {
        for divider in [1, 2, 5, 10, 50, 100] {
            let expected: Vec<usize> = (0..10_000).step_by(divider).collect();
            assert_eq!(kept(1.0 / divider as f64, 10_000), expected, "1/{divider}");
        }
    }

    #[test]
    fn downsampler_averages_fractional_ratios() {
        assert_eq!(kept(0.3, 10_000).len(), 3_000);
        assert_eq!(kept(7.0, 100).len(), 100);
    }

    #[test]
    fn downsampler_applies_a_faster_rate_immediately() {
        let mut downsampler = Downsampler::default();
        assert!(downsampler.keep(0.01));
        assert!(!downsampler.keep(1.0)); // earns a full credit...
        assert!((0..100).all(|_| downsampler.keep(1.0))); // ...and spends it from here on
    }

    #[test]
    fn totals_integrate_and_skip() {
        let at = |timestamp_ms, current_a: f32| Sample {
            timestamp_ms,
            current_a,
            power_w: 5.0 * current_a,
            ..Sample::default()
        };
        let mut totals = Totals::default();
        totals.add(&at(0, 0.0));
        totals.add(&at(3_600_000, 2.0)); // ramp 0 -> 2 A over an hour: 1 Ah, 5 Wh
        assert!((totals.capacity_mah() - 1000.0).abs() < 1e-6);
        assert!((totals.energy_wh() - 5.0).abs() < 1e-9);

        totals.skip_to(&at(7_200_000, 2.0)); // paused for an hour
        totals.add(&at(7_200_000, 2.0));
        assert!((totals.energy_wh() - 5.0).abs() < 1e-9);
    }
}
