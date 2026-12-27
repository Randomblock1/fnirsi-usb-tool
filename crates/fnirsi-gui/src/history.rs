//! Recorded measurements, and turning them into plot lines.
//!
//! The history can hold tens of millions of records, but a plot is only a
//! couple of thousand pixels wide. Lines are therefore decimated to the minimum
//! and maximum of each of a fixed number of buckets, and those extremes come
//! from precomputed summaries, so that drawing a frame costs about the same
//! however long the recording is.

use fnirsi_protocol::Sample;
use std::collections::VecDeque;
use std::ops::Range;

/// One sample along with the energy and capacity accumulated up to it.
#[derive(Debug, Clone, Copy)]
pub struct Record {
    pub sample: Sample,
    pub energy_wh: f32,
    pub capacity_mah: f32,
}

impl Record {
    /// A record that breaks the plot lines, e.g. where recording was paused.
    const fn gap(timestamp_ms: u64) -> Self {
        Self {
            sample: Sample {
                timestamp_ms,
                voltage_v: f32::NAN,
                current_a: f32::NAN,
                power_w: f32::NAN,
                dp_v: f32::NAN,
                dn_v: f32::NAN,
                temp_c: f32::NAN,
                raw_voltage: 0,
                raw_current: 0,
            },
            energy_wh: f32::NAN,
            capacity_mah: f32::NAN,
        }
    }

    const fn is_gap(&self) -> bool {
        self.sample.voltage_v.is_nan()
    }

    fn time_s(&self) -> f64 {
        self.sample.timestamp_ms as f64 / 1000.0
    }
}

/// A plottable quantity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Voltage,
    Current,
    Power,
    DPlus,
    DMinus,
    Temperature,
    Energy,
    Capacity,
}

impl Channel {
    const COUNT: usize = 8;
    const ALL: [Self; Self::COUNT] = [
        Self::Voltage,
        Self::Current,
        Self::Power,
        Self::DPlus,
        Self::DMinus,
        Self::Temperature,
        Self::Energy,
        Self::Capacity,
    ];

    const fn of(self, record: &Record) -> f32 {
        match self {
            Self::Voltage => record.sample.voltage_v,
            Self::Current => record.sample.current_a,
            Self::Power => record.sample.power_w,
            Self::DPlus => record.sample.dp_v,
            Self::DMinus => record.sample.dn_v,
            Self::Temperature => record.sample.temp_c,
            Self::Energy => record.energy_wh,
            Self::Capacity => record.capacity_mah,
        }
    }
}

/// Minimum and maximum of a set of values.
#[derive(Clone, Copy, Debug, PartialEq)]
struct MinMax {
    min: f32,
    max: f32,
}

impl MinMax {
    const EMPTY: Self = Self {
        min: f32::INFINITY,
        max: f32::NEG_INFINITY,
    };

    /// Ignores NaN, because `f32::min` and `f32::max` do.
    const fn merge(&mut self, other: Self) {
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    const fn add(&mut self, value: f32) {
        self.merge(Self {
            min: value,
            max: value,
        });
    }

    fn is_empty(self) -> bool {
        self.min > self.max
    }
}

/// Extremes of a run of consecutive records.
#[derive(Clone, Copy, Debug)]
struct Summary {
    channels: [MinMax; Channel::COUNT],
    has_gap: bool,
}

impl Summary {
    const EMPTY: Self = Self {
        channels: [MinMax::EMPTY; Channel::COUNT],
        has_gap: false,
    };
}

/// Summaries of every `span` consecutive records.
///
/// Summary boundaries are multiples of `span` in *absolute* record numbers,
/// which count from the start of the recording and don't shift when old records
/// are evicted.
#[derive(Debug)]
struct Level {
    span: usize,
    summaries: VecDeque<Summary>,
    /// Absolute number of the first retained summary.
    first: usize,
}

impl Level {
    const fn new(span: usize) -> Self {
        Self {
            span,
            summaries: VecDeque::new(),
            first: 0,
        }
    }

    /// Add the record with the given absolute number, which must be the next.
    fn push(&mut self, number: usize, record: &Record) {
        if number.is_multiple_of(self.span) {
            self.summaries.push_back(Summary::EMPTY);
        }
        let summary = self.summaries.back_mut().expect("record 0 adds one");
        for (min_max, channel) in summary.channels.iter_mut().zip(Channel::ALL) {
            min_max.add(channel.of(record));
        }
        summary.has_gap |= record.is_gap();
    }

    /// Forget summaries that only cover records before `first_record`. One that
    /// is partly evicted stays, and must not be used as a whole any more.
    fn evict_before(&mut self, first_record: usize) {
        let first = first_record / self.span;
        let evicted = (first - self.first).min(self.summaries.len());
        self.summaries.drain(..evicted);
        self.first = first;
    }

    fn get(&self, number: usize) -> &Summary {
        &self.summaries[number - self.first]
    }
}

/// How many records each level's summaries cover, from fine to coarse.
///
/// Drawing uses the coarsest level that still has a summary per bucket. The
/// steps of 32 bound the work per bucket to 32 records or summaries, up to
/// histories of 32 × 1024 records per bucket. Costs about 2 bytes per record.
const LEVEL_SPANS: [usize; 2] = [32, 1024];

/// Bounded storage for the records being plotted.
#[derive(Debug)]
pub struct History {
    records: VecDeque<Record>,
    levels: [Level; LEVEL_SPANS.len()],
    /// Absolute number of the first retained record.
    first: usize,
    capacity: usize,
}

impl History {
    /// Memory used per record, not counting the small overhead of summaries.
    pub const BYTES_PER_RECORD: usize = size_of::<Record>();

    pub fn new(capacity: usize) -> Self {
        Self {
            records: VecDeque::with_capacity(capacity),
            levels: LEVEL_SPANS.map(Level::new),
            first: 0,
            capacity,
        }
    }

    /// Append a record, discarding the oldest one if the history is full.
    /// Timestamps must not decrease.
    pub fn push(&mut self, record: Record) {
        if self.is_full() {
            self.evict(1);
        }
        let number = self.first + self.records.len();
        self.records.push_back(record);
        for level in &mut self.levels {
            level.push(number, &record);
        }
    }

    /// Break the plot lines at the given time.
    pub fn push_gap(&mut self, timestamp_ms: u64) {
        self.push(Record::gap(timestamp_ms));
    }

    fn evict(&mut self, count: usize) {
        self.records.drain(..count);
        self.first += count;
        for level in &mut self.levels {
            level.evict_before(self.first);
        }
    }

    pub fn clear(&mut self) {
        self.records.clear();
        self.levels = LEVEL_SPANS.map(Level::new);
        self.first = 0;
    }

    /// Change the capacity, dropping the oldest records if there are too many.
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.evict(self.records.len().saturating_sub(capacity));
    }

    /// Allocate room for a known number of additional records.
    pub fn reserve(&mut self, additional: usize) {
        self.records.reserve_exact(additional);
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.records.len() >= self.capacity
    }

    /// Memory occupied by the records stored so far.
    pub fn memory_bytes(&self) -> usize {
        let summaries: usize = self.levels.iter().map(|l| l.summaries.len()).sum();
        self.records.len() * Self::BYTES_PER_RECORD + summaries * size_of::<Summary>()
    }

    /// The recorded samples, without gaps.
    pub fn samples(&self) -> impl Iterator<Item = Sample> + '_ {
        self.records
            .iter()
            .filter(|r| !r.is_gap())
            .map(|r| r.sample)
    }

    /// Latest reading of a channel.
    pub fn latest(&self, channel: Channel) -> Option<f64> {
        // Gaps never pile up, so this looks at one or two records.
        let record = self.records.iter().rev().find(|r| !r.is_gap())?;
        Some(channel.of(record).into())
    }

    /// Time and value of the reading nearest to the given time in seconds, if
    /// the time is within a second of the recorded range.
    pub fn nearest(&self, channel: Channel, time_s: f64) -> Option<[f64; 2]> {
        let (first, last) = (self.records.front()?, self.records.back()?);
        if time_s < first.time_s() - 1.0 || time_s > last.time_s() + 1.0 {
            return None;
        }
        let after = self.records.partition_point(|r| r.time_s() < time_s);
        let distance = |r: &&Record| (r.time_s() - time_s).abs();
        let nearest = [after.checked_sub(1), Some(after)]
            .into_iter()
            .filter_map(|i| self.records.get(i?))
            .filter(|r| !r.is_gap())
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))?;
        Some([nearest.time_s(), channel.of(nearest).into()])
    }

    /// Indices of the records within a time range in seconds, plus one on each
    /// side so that lines continue past the edge of the plot.
    fn visible(&self, (from_s, to_s): (f64, f64)) -> Range<usize> {
        let start = self.records.partition_point(|r| r.time_s() < from_s);
        let end = self.records.partition_point(|r| r.time_s() <= to_s);
        start.saturating_sub(1)..(end + 1).min(self.records.len())
    }

    /// Points of a channel's line, as `[seconds, value]`. Separate segments are
    /// separated by gaps.
    ///
    /// With `max_points`, more records than that are reduced to the extremes of
    /// evenly sized buckets, drawn at the time of the record in the middle of
    /// the bucket.
    ///
    /// `time_range` restricts the line to what is visible. It is ignored unless
    /// clearly zoomed in, because `egui_plot` fits its automatic bounds to the
    /// points it's given: leaving some out would shrink the view every frame.
    pub fn line(
        &self,
        channel: Channel,
        max_points: Option<usize>,
        time_range: Option<(f64, f64)>,
    ) -> Vec<Vec<[f64; 2]>> {
        let (Some(first), Some(last)) = (self.records.front(), self.records.back()) else {
            return Vec::new();
        };
        let mut segments = Segments::default();
        let Some(max_points) = max_points else {
            segments.extend_from_records(self.records.iter(), channel);
            return segments.finish();
        };

        let duration = last.time_s() - first.time_s();
        let range = time_range
            .filter(|(from, to)| to - from < duration * 0.9)
            .map_or(0..self.records.len(), |range| self.visible(range));
        if range.len() <= max_points {
            segments.extend_from_records(self.records.range(range), channel);
            return segments.finish();
        }

        let buckets = (max_points / 2).max(1);
        let level = self
            .levels
            .iter()
            .rfind(|level| level.span * buckets <= range.len());
        // Align bucket boundaries with the summaries, so that each summary falls
        // into a single bucket.
        let span = level.map_or(1, |level| level.span);
        let (start, end) = (self.first + range.start, self.first + range.end);
        let first_span = start / span;
        let spans = end.div_ceil(span) - first_span;

        for bucket in 0..buckets {
            let boundary = |b: usize| ((first_span + b * spans / buckets) * span).clamp(start, end);
            let records = boundary(bucket)..boundary(bucket + 1);
            if records.is_empty() {
                continue;
            }
            let middle = usize::midpoint(records.start, records.end) - self.first;
            let time_s = self.records[middle].time_s();
            let (min_max, has_gap) = self.summarize(channel, records, level);
            if !min_max.is_empty() {
                segments.push([time_s, min_max.min.into()]);
                segments.push([time_s, min_max.max.into()]);
            }
            if has_gap {
                segments.split();
            }
        }
        segments.finish()
    }

    /// Extremes of a channel over a range of absolute record numbers, and
    /// whether the range contains a gap.
    fn summarize(
        &self,
        channel: Channel,
        records: Range<usize>,
        level: Option<&Level>,
    ) -> (MinMax, bool) {
        let mut result = MinMax::EMPTY;
        let mut has_gap = false;
        let mut scan = |range: Range<usize>| {
            for record in self
                .records
                .range(range.start - self.first..range.end - self.first)
            {
                result.add(channel.of(record));
                has_gap |= record.is_gap();
            }
        };

        let Some(level) = level else {
            scan(records);
            return (result, has_gap);
        };
        // Whole summaries in the middle, single records at either end.
        let whole = records.start.div_ceil(level.span)..records.end / level.span;
        if whole.is_empty() {
            scan(records);
            return (result, has_gap);
        }
        scan(records.start..whole.start * level.span);
        scan(whole.end * level.span..records.end);
        for number in whole {
            let summary = level.get(number);
            result.merge(summary.channels[channel as usize]);
            has_gap |= summary.has_gap;
        }
        (result, has_gap)
    }
}

/// Collects points into line segments.
#[derive(Default)]
struct Segments {
    finished: Vec<Vec<[f64; 2]>>,
    current: Vec<[f64; 2]>,
}

impl Segments {
    fn extend_from_records<'a>(
        &mut self,
        records: impl ExactSizeIterator<Item = &'a Record>,
        channel: Channel,
    ) {
        self.current.reserve(records.len());
        for record in records {
            if record.is_gap() {
                self.split();
            } else {
                self.push([record.time_s(), channel.of(record).into()]);
            }
        }
    }

    fn push(&mut self, point: [f64; 2]) {
        self.current.push(point);
    }

    fn split(&mut self) {
        if !self.current.is_empty() {
            self.finished.push(std::mem::take(&mut self.current));
        }
    }

    fn finish(mut self) -> Vec<Vec<[f64; 2]>> {
        self.split();
        self.finished
    }
}

#[cfg(test)]
// Values pass through unchanged, so exact comparison is what's wanted.
#[allow(clippy::float_cmp)]
pub mod tests {
    use super::*;

    /// Deterministic noise in 0..1.
    pub fn noise(n: usize) -> f32 {
        let hash = (n as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        ((hash ^ (hash >> 29)) >> 40) as f32 / (1_u64 << 24) as f32
    }

    /// Every channel gets different values, so that mix-ups are noticed.
    pub fn record(n: usize) -> Record {
        let value = |channel: usize| noise(n * Channel::COUNT + channel) + channel as f32;
        Record {
            sample: Sample {
                timestamp_ms: n as u64 * 10,
                voltage_v: value(0),
                current_a: value(1),
                power_w: value(2),
                dp_v: value(3),
                dn_v: value(4),
                temp_c: value(5),
                raw_voltage: n as u32,
                raw_current: 0,
            },
            energy_wh: value(6),
            capacity_mah: value(7),
        }
    }

    /// `pushed` records in a history that retains `capacity`, with a gap
    /// wherever `is_gap` says so.
    fn history(pushed: usize, capacity: usize, is_gap: impl Fn(usize) -> bool) -> History {
        let mut history = History::new(capacity);
        for n in 0..pushed {
            if is_gap(n) {
                history.push_gap(n as u64 * 10);
            } else {
                history.push(record(n));
            }
        }
        history
    }

    #[test]
    fn records_stay_compact() {
        assert_eq!(History::BYTES_PER_RECORD, 48);
        assert_eq!(size_of::<Summary>(), 68);
    }

    #[test]
    fn summaries_match_a_scan_of_the_records() {
        // Evicted by various amounts, relative to both levels' boundaries.
        for (pushed, capacity) in [(5000, 5000), (5000, 3000), (5000, 1024), (4096, 2047)] {
            let mut history = history(pushed, capacity, |n| n % 700 == 3);
            for shrink_to in [capacity, capacity / 2, 40, 1] {
                history.set_capacity(shrink_to);
                let numbers = history.first..history.first + history.len();
                for level in &history.levels {
                    for start in numbers.clone().step_by(97) {
                        for len in [1, 31, 33, 1000, 4000] {
                            let range = start..(start + len).min(numbers.end);
                            for channel in Channel::ALL {
                                assert_eq!(
                                    history.summarize(channel, range.clone(), Some(level)),
                                    history.summarize(channel, range.clone(), None),
                                    "{channel:?} {range:?} span {}",
                                    level.span
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn history_keeps_working_after_being_emptied() {
        let mut history = history(1500, 2000, |_| false);
        history.set_capacity(0);
        assert!(history.is_empty());
        history.set_capacity(2000);
        for n in 1500..3000 {
            history.push(record(n));
        }
        let all = history.first..history.first + history.len();
        for level in &history.levels {
            assert_eq!(
                history.summarize(Channel::Power, all.clone(), Some(level)),
                history.summarize(Channel::Power, all.clone(), None)
            );
        }
    }

    #[test]
    fn decimated_lines_keep_the_extremes() {
        // Uses raw records, the fine level, and the coarse level respectively.
        for n in [900, 5_000, 200_000] {
            let history = history(n, n, |_| false);
            for channel in Channel::ALL {
                let [line] = &history.line(channel, Some(200), None)[..] else {
                    panic!("expected one segment");
                };
                assert!((150..=200).contains(&line.len()), "{}", line.len());
                assert!(line.is_sorted_by_key(|p| p[0]));

                let fold = |f: fn(f64, f64) -> f64, points: &mut dyn Iterator<Item = f64>| {
                    points.reduce(f).unwrap()
                };
                let values = || history.records.iter().map(|r| f64::from(channel.of(r)));
                let drawn = || line.iter().map(|p| p[1]);
                assert_eq!(fold(f64::min, &mut drawn()), fold(f64::min, &mut values()));
                assert_eq!(fold(f64::max, &mut drawn()), fold(f64::max, &mut values()));
            }
        }
    }

    #[test]
    fn gaps_split_lines_at_every_zoom_level() {
        for n in [100, 900, 5_000, 200_000] {
            let gaps = [n / 4, n / 2];
            let history = history(n, n, |i| gaps.contains(&i));
            for max_points in [None, Some(200)] {
                let segments = history.line(Channel::Voltage, max_points, None);
                assert_eq!(segments.len(), 3, "{n} records, {max_points:?}");
                assert!(segments.iter().flatten().all(|p| p[1].is_finite()));
            }
        }
    }

    #[test]
    fn short_or_undecimated_lines_contain_every_record() {
        let history = history(500, 500, |_| false);
        let expected: Vec<_> = (0..500)
            .map(|n| [n as f64 / 100.0, record(n).sample.current_a.into()])
            .collect();
        for max_points in [None, Some(500)] {
            assert_eq!(
                history.line(Channel::Current, max_points, None),
                std::slice::from_ref(&expected)
            );
        }
        let empty = History::new(10).line(Channel::Current, None, None);
        assert_eq!(empty.len(), 0);
    }

    #[test]
    fn zooming_in_restricts_the_line() {
        let history = history(10_000, 10_000, |_| false); // 100 s
        let times = |range| {
            let line = history
                .line(Channel::Voltage, Some(1000), Some(range))
                .concat();
            (line.len(), line[0][0], line[line.len() - 1][0])
        };
        // One extra record on each side.
        assert_eq!(times((10.0, 11.0)), (103, 9.99, 11.01));
        // Barely zoomed in: draw everything, or automatic bounds would shrink.
        let (_, first, last) = times((5.0, 98.0));
        assert!(first < 0.2 && last > 99.8);
        // Entirely beside the data.
        assert!(times((-10.0, -5.0)).0 <= 1);
        assert!(times((200.0, 205.0)).0 <= 1);
    }

    #[test]
    fn nearest_reading() {
        let history = history(100, 100, |n| n == 50);
        let time = |t| history.nearest(Channel::Voltage, t).map(|[t, _]| t);
        assert_eq!(time(0.204), Some(0.20));
        assert_eq!(time(0.206), Some(0.21));
        assert_eq!(time(-0.5), Some(0.0));
        assert_eq!(time(1.5), Some(0.99));
        assert_eq!(time(-1.5), None);
        assert_eq!(time(2.5), None);
        assert_eq!(time(0.501), Some(0.51)); // not the gap at 0.50
        assert_eq!(
            history.nearest(Channel::Power, 0.2).unwrap()[1],
            f64::from(record(20).sample.power_w)
        );
    }

    #[test]
    fn samples_and_latest_skip_gaps() {
        let history = history(10, 8, |n| n == 5 || n == 9);
        let numbers: Vec<_> = history.samples().map(|s| s.raw_voltage).collect();
        assert_eq!(numbers, [2, 3, 4, 6, 7, 8]);
        let expected = f64::from(record(8).energy_wh);
        assert_eq!(history.latest(Channel::Energy), Some(expected));
        assert_eq!(History::new(1).latest(Channel::Energy), None);
    }
}
