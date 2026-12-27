//! Reading and writing recordings: CSV, JSON Lines, XLSX, optional Parquet, and
//! (read-only) the vendor's `.cfn` format.

use crate::cfn;
use crate::device::Transport;
use crate::sample::Sample;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write as _};
use std::path::Path;

/// Column names, in file order. Bluetooth recordings only have the first
/// [`BLUETOOTH_COLUMNS`]. Must match the field order of [`Sample`].
const COLUMNS: [&str; 9] = [
    "timestamp_ms",
    "voltage_v",
    "current_a",
    "power_w",
    "dp_v",
    "dn_v",
    "temp_c",
    "raw_voltage",
    "raw_current",
];
const BLUETOOTH_COLUMNS: usize = 6;

/// Data rows that fit in one Excel sheet below the header.
const MAX_SHEET_ROWS: u32 = 1_048_575;

/// Serializes the columns available over Bluetooth.
#[derive(Serialize)]
struct BluetoothRow {
    timestamp_ms: u64,
    voltage_v: f32,
    current_a: f32,
    power_w: f32,
    dp_v: f32,
    dn_v: f32,
}

impl From<&Sample> for BluetoothRow {
    fn from(s: &Sample) -> Self {
        Self {
            timestamp_ms: s.timestamp_ms,
            voltage_v: s.voltage_v,
            current_a: s.current_a,
            power_w: s.power_w,
            dp_v: s.dp_v,
            dn_v: s.dn_v,
        }
    }
}

/// All columns as numbers. `f64` holds every value exactly (timestamps up to
/// 2^53 ms).
fn to_row(s: &Sample) -> [f64; COLUMNS.len()] {
    [
        s.timestamp_ms as f64,
        s.voltage_v.into(),
        s.current_a.into(),
        s.power_w.into(),
        s.dp_v.into(),
        s.dn_v.into(),
        s.temp_c.into(),
        s.raw_voltage.into(),
        s.raw_current.into(),
    ]
}

const fn from_row(row: [f64; COLUMNS.len()]) -> Sample {
    Sample {
        timestamp_ms: row[0] as u64,
        voltage_v: row[1] as f32,
        current_a: row[2] as f32,
        power_w: row[3] as f32,
        dp_v: row[4] as f32,
        dn_v: row[5] as f32,
        temp_c: row[6] as f32,
        raw_voltage: row[7] as u32,
        raw_current: row[8] as u32,
    }
}

/// A file format that recordings can be written to and read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    #[default]
    Csv,
    Jsonl,
    Xlsx,
    #[cfg(feature = "parquet")]
    Parquet,
}

impl Format {
    pub const ALL: &[Self] = &[
        Self::Csv,
        Self::Jsonl,
        Self::Xlsx,
        #[cfg(feature = "parquet")]
        Self::Parquet,
    ];

    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Jsonl => "jsonl",
            Self::Xlsx => "xlsx",
            #[cfg(feature = "parquet")]
            Self::Parquet => "parquet",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV (.csv)",
            Self::Jsonl => "JSON Lines (.jsonl)",
            Self::Xlsx => "Excel Spreadsheet (.xlsx)",
            #[cfg(feature = "parquet")]
            Self::Parquet => "Parquet (.parquet)",
        }
    }

    /// Determine the format from a path's extension.
    pub fn from_path(path: &Path) -> Result<Self> {
        match extension(path).as_str() {
            "csv" => Ok(Self::Csv),
            "jsonl" | "ndjson" => Ok(Self::Jsonl),
            "xlsx" => Ok(Self::Xlsx),
            #[cfg(feature = "parquet")]
            "parquet" | "parq" => Ok(Self::Parquet),
            #[cfg(not(feature = "parquet"))]
            "parquet" | "parq" => {
                bail!("Parquet support is disabled. Rebuild with `--features parquet`.")
            }
            other => {
                let supported: Vec<_> = Self::ALL.iter().map(|f| f.extension()).collect();
                bail!(
                    "Unsupported file extension '.{other}'. Use one of: {}.",
                    supported.join(", ")
                )
            }
        }
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_lowercase()
}

/// Extensions accepted by [`read`].
pub const READABLE_EXTENSIONS: &[&str] = &[
    "csv",
    "cfn",
    "jsonl",
    "ndjson",
    "xlsx",
    #[cfg(feature = "parquet")]
    "parquet",
    #[cfg(feature = "parquet")]
    "parq",
];

/// Read a recording, choosing the format by file extension. Columns missing
/// from the file read as zero.
pub fn read(path: &Path) -> Result<Vec<Sample>> {
    if extension(path) == "cfn" {
        return cfn::read_cfn(path);
    }
    match Format::from_path(path)? {
        Format::Csv => read_csv(path),
        Format::Jsonl => read_jsonl(path),
        Format::Xlsx => read_xlsx(path),
        #[cfg(feature = "parquet")]
        Format::Parquet => parquet_io::read(path),
    }
}

/// Write a complete recording. Returns the number of samples written.
pub fn write(
    path: &Path,
    format: Format,
    transport: Transport,
    samples: impl IntoIterator<Item = Sample>,
) -> Result<usize> {
    let mut writer = Writer::create(path, format, transport)?;
    let mut count = 0;
    for sample in samples {
        writer.write(&sample)?;
        count += 1;
    }
    writer.finish()?;
    Ok(count)
}

/// Writes a recording sample by sample, in constant memory for every format.
///
/// XLSX and Parquet files only become valid once [`finish`](Self::finish) runs.
pub struct Writer {
    sink: Sink,
    transport: Transport,
}

enum Sink {
    Csv(Box<csv::Writer<File>>),
    Jsonl(BufWriter<File>),
    Xlsx(Box<XlsxSink>),
    #[cfg(feature = "parquet")]
    Parquet(Box<parquet_io::ParquetSink>),
}

impl Writer {
    /// Create the file, failing right away if that isn't possible.
    pub fn create(path: &Path, format: Format, transport: Transport) -> Result<Self> {
        let file =
            File::create(path).with_context(|| format!("Failed to create {}", path.display()))?;
        let sink = match format {
            Format::Csv => Sink::Csv(Box::new(csv::Writer::from_writer(file))),
            Format::Jsonl => Sink::Jsonl(BufWriter::new(file)),
            Format::Xlsx => Sink::Xlsx(Box::new(XlsxSink::new(file, transport))),
            #[cfg(feature = "parquet")]
            Format::Parquet => {
                Sink::Parquet(Box::new(parquet_io::ParquetSink::new(file, transport)?))
            }
        };
        Ok(Self { sink, transport })
    }

    pub fn write(&mut self, sample: &Sample) -> Result<()> {
        match &mut self.sink {
            Sink::Csv(w) => match self.transport {
                Transport::Usb => w.serialize(sample)?,
                Transport::Bluetooth => w.serialize(BluetoothRow::from(sample))?,
            },
            Sink::Jsonl(w) => write_json_line(w, sample, self.transport)?,
            Sink::Xlsx(sink) => sink.write(sample)?,
            #[cfg(feature = "parquet")]
            Sink::Parquet(sink) => sink.write(sample)?,
        }
        Ok(())
    }

    /// Write out everything still buffered and complete the file.
    pub fn finish(self) -> Result<()> {
        match self.sink {
            Sink::Csv(mut w) => w.flush()?,
            Sink::Jsonl(mut w) => w.flush()?,
            Sink::Xlsx(sink) => sink.finish()?,
            #[cfg(feature = "parquet")]
            Sink::Parquet(sink) => sink.finish()?,
        }
        Ok(())
    }
}

const fn column_count(transport: Transport) -> usize {
    match transport {
        Transport::Usb => COLUMNS.len(),
        Transport::Bluetooth => BLUETOOTH_COLUMNS,
    }
}

/// Write a sample as one line of JSON.
pub fn write_json_line(
    mut w: impl std::io::Write,
    sample: &Sample,
    transport: Transport,
) -> Result<()> {
    match transport {
        Transport::Usb => serde_json::to_writer(&mut w, sample)?,
        Transport::Bluetooth => serde_json::to_writer(&mut w, &BluetoothRow::from(sample))?,
    }
    w.write_all(b"\n")?;
    Ok(())
}

/// Read samples from a CSV file with a header row.
fn read_csv(path: &Path) -> Result<Vec<Sample>> {
    let mut reader = csv::Reader::from_path(path)?;
    Ok(reader.deserialize().collect::<Result<_, _>>()?)
}

/// Read samples from a JSON Lines file, skipping blank lines.
fn read_jsonl(path: &Path) -> Result<Vec<Sample>> {
    let mut samples = Vec::new();
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        if !line.trim().is_empty() {
            samples.push(serde_json::from_str(&line)?);
        }
    }
    Ok(samples)
}

/// Streams rows into a workbook, continuing on a new sheet whenever one is full.
struct XlsxSink {
    file: File,
    workbook: rust_xlsxwriter::Workbook,
    columns: usize,
    max_rows: u32,
    /// Rows used in the last sheet, including its header.
    rows: u32,
}

impl XlsxSink {
    fn new(file: File, transport: Transport) -> Self {
        Self {
            file,
            workbook: rust_xlsxwriter::Workbook::new(),
            columns: column_count(transport),
            max_rows: MAX_SHEET_ROWS,
            rows: 0,
        }
    }

    fn write(&mut self, sample: &Sample) -> Result<()> {
        if self.rows == 0 || self.rows > self.max_rows {
            self.start_sheet()?;
        }
        let last = self.workbook.worksheets().len() - 1;
        let sheet = self.workbook.worksheet_from_index(last)?;
        for (column, value) in (0..).zip(&to_row(sample)[..self.columns]) {
            sheet.write_number(self.rows, column, *value)?;
        }
        self.rows += 1;
        Ok(())
    }

    fn start_sheet(&mut self) -> Result<()> {
        // Constant memory mode spools finished rows to a temporary file.
        let sheet = self.workbook.add_worksheet_with_constant_memory()?;
        sheet.write_row(0, 0, COLUMNS[..self.columns].iter().copied())?;
        self.rows = 1;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        if self.rows == 0 {
            self.start_sheet()?;
        }
        self.workbook.save_to_writer(self.file)?;
        Ok(())
    }
}

/// Read samples from every sheet that has at least one of our column headers.
fn read_xlsx(path: &Path) -> Result<Vec<Sample>> {
    use calamine::{DataType as _, Reader as _, Xlsx, open_workbook};

    let mut workbook: Xlsx<_> = open_workbook(path).context("Failed to open xlsx")?;
    let mut samples = Vec::new();
    let mut found_header = false;
    for name in workbook.sheet_names() {
        let range = workbook.worksheet_range(&name)?;
        let mut rows = range.rows();
        let Some(header) = rows.next() else {
            continue;
        };
        let indices = COLUMNS.map(|column| {
            header
                .iter()
                .position(|cell| cell.get_string() == Some(column))
        });
        if indices.iter().all(Option::is_none) {
            continue;
        }
        found_header = true;
        samples.extend(rows.map(|row| {
            from_row(indices.map(|index| {
                index
                    .and_then(|i| row.get(i))
                    .and_then(calamine::DataType::as_f64)
                    .unwrap_or(0.0)
            }))
        }));
    }
    if !found_header {
        bail!("No sheet has a header row with known columns such as `timestamp_ms`");
    }
    Ok(samples)
}

#[cfg(feature = "parquet")]
mod parquet_io {
    use super::{COLUMNS, column_count, from_row};
    use crate::device::Transport;
    use crate::sample::Sample;
    use anyhow::Result;
    use arrow_array::{
        ArrayRef, Float32Array, Float64Array, Int32Array, Int64Array, RecordBatch, UInt32Array,
        UInt64Array,
    };
    use parquet::arrow::ArrowWriter;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use std::fs::File;
    use std::path::Path;
    use std::sync::Arc;

    /// Samples collected before they are handed to the Arrow writer.
    const BATCH_SAMPLES: usize = 8192;

    pub struct ParquetSink {
        writer: ArrowWriter<File>,
        columns: usize,
        batch: Vec<Sample>,
    }

    impl ParquetSink {
        pub fn new(file: File, transport: Transport) -> Result<Self> {
            let columns = column_count(transport);
            let schema = to_batch(&[], columns)?.schema();
            Ok(Self {
                writer: ArrowWriter::try_new(file, schema, None)?,
                columns,
                batch: Vec::with_capacity(BATCH_SAMPLES),
            })
        }

        pub fn write(&mut self, sample: &Sample) -> Result<()> {
            self.batch.push(*sample);
            if self.batch.len() == BATCH_SAMPLES {
                self.write_batch()?;
            }
            Ok(())
        }

        fn write_batch(&mut self) -> Result<()> {
            self.writer.write(&to_batch(&self.batch, self.columns)?)?;
            self.batch.clear();
            Ok(())
        }

        pub fn finish(mut self) -> Result<()> {
            self.write_batch()?;
            self.writer.close()?;
            Ok(())
        }
    }

    /// Transpose samples into one array per column, in [`COLUMNS`] order.
    fn to_batch(samples: &[Sample], columns: usize) -> Result<RecordBatch> {
        let floats = |get: fn(&Sample) -> f32| -> ArrayRef {
            Arc::new(Float32Array::from_iter_values(samples.iter().map(get)))
        };
        let integers = |get: fn(&Sample) -> u32| -> ArrayRef {
            Arc::new(UInt32Array::from_iter_values(samples.iter().map(get)))
        };
        let timestamps = UInt64Array::from_iter_values(samples.iter().map(|s| s.timestamp_ms));
        let arrays: [ArrayRef; COLUMNS.len()] = [
            Arc::new(timestamps),
            floats(|s| s.voltage_v),
            floats(|s| s.current_a),
            floats(|s| s.power_w),
            floats(|s| s.dp_v),
            floats(|s| s.dn_v),
            floats(|s| s.temp_c),
            integers(|s| s.raw_voltage),
            integers(|s| s.raw_current),
        ];
        let named = COLUMNS.into_iter().zip(arrays).take(columns);
        Ok(RecordBatch::try_from_iter_with_nullable(
            named.map(|(name, array)| (name, array, false)),
        )?)
    }

    pub fn read(path: &Path) -> Result<Vec<Sample>> {
        let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?.build()?;
        let mut samples = Vec::new();
        for batch in reader {
            let batch = batch?;
            let columns = COLUMNS.map(|name| column_values(&batch, name));
            samples.extend((0..batch.num_rows()).map(|row| {
                from_row(std::array::from_fn(|c| {
                    columns[c].get(row).copied().unwrap_or(0.0)
                }))
            }));
        }
        Ok(samples)
    }

    /// A column's values with nulls as zero, or nothing if the column is absent
    /// or not numeric. Accepts more types than we write so that files produced
    /// by other tools load too.
    #[allow(clippy::cast_lossless)] // the macro covers types that need `as`
    fn column_values(batch: &RecordBatch, name: &str) -> Vec<f64> {
        let Some(column) = batch.column_by_name(name) else {
            return Vec::new();
        };
        macro_rules! try_types {
            ($($array:ty),*) => {$(
                if let Some(array) = column.as_any().downcast_ref::<$array>() {
                    return array.iter().map(|v| v.map_or(0.0, |v| v as f64)).collect();
                }
            )*};
        }
        try_types!(
            Float32Array,
            Float64Array,
            UInt64Array,
            UInt32Array,
            Int64Array,
            Int32Array
        );
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A path in the temp directory that is deleted when dropped.
    struct TempPath(PathBuf);

    impl TempPath {
        fn new(extension: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = format!("fnirsi-test-{}-{n}.{extension}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn samples(n: u32) -> Vec<Sample> {
        (0..n)
            .map(|i| Sample {
                timestamp_ms: 100 + u64::from(i) * 10,
                voltage_v: 5.1 + i as f32,
                current_a: 1.2,
                power_w: 6.12,
                dp_v: 0.662,
                dn_v: 0.1,
                temp_c: 31.5,
                raw_voltage: 510_000 + i,
                raw_current: u32::MAX,
            })
            .collect()
    }

    #[test]
    fn every_format_round_trips_exactly() {
        for &format in Format::ALL {
            // Spans several Parquet batches.
            for n in [0, 1, 20_000] {
                let path = TempPath::new(format.extension());
                let original = samples(n);
                let written = write(&path.0, format, Transport::Usb, original.iter().copied());
                assert_eq!(written.unwrap(), original.len());
                assert_eq!(read(&path.0).unwrap(), original, "{format:?}, {n} samples");
            }
        }
    }

    #[test]
    fn bluetooth_files_omit_columns_that_read_back_as_zero() {
        for &format in Format::ALL {
            let path = TempPath::new(format.extension());
            write(&path.0, format, Transport::Bluetooth, samples(3)).unwrap();
            let expected: Vec<_> = samples(3)
                .into_iter()
                .map(|s| Sample {
                    temp_c: 0.0,
                    raw_voltage: 0,
                    raw_current: 0,
                    ..s
                })
                .collect();
            assert_eq!(read(&path.0).unwrap(), expected, "{format:?}");
        }
    }

    /// The headers come from serde for some formats and `COLUMNS` for others.
    #[test]
    fn headers_agree_between_formats() {
        for (transport, columns) in [
            (Transport::Usb, &COLUMNS[..]),
            (Transport::Bluetooth, &COLUMNS[..BLUETOOTH_COLUMNS]),
        ] {
            let path = TempPath::new("csv");
            write(&path.0, Format::Csv, transport, samples(1)).unwrap();
            let text = std::fs::read_to_string(&path.0).unwrap();
            assert_eq!(text.lines().next().unwrap(), columns.join(","));
        }
    }

    #[test]
    fn xlsx_continues_on_a_new_sheet_when_full() {
        let path = TempPath::new("xlsx");
        let original = samples(25);
        let mut sink = XlsxSink::new(File::create(&path.0).unwrap(), Transport::Usb);
        sink.max_rows = 10;
        for sample in &original {
            sink.write(sample).unwrap();
        }
        assert_eq!(sink.workbook.worksheets().len(), 3);
        sink.finish().unwrap();
        assert_eq!(read(&path.0).unwrap(), original);
    }

    #[test]
    fn xlsx_columns_are_matched_by_name() {
        let path = TempPath::new("xlsx");
        let mut workbook = rust_xlsxwriter::Workbook::new();
        workbook.add_worksheet().write(0, 0, "notes").unwrap(); // unrelated sheet
        let sheet = workbook.add_worksheet();
        sheet
            .write_row(0, 0, ["power_w", "comment", "timestamp_ms", "voltage_v"])
            .unwrap();
        sheet.write(1, 0, 6.0).unwrap();
        sheet.write(1, 1, "hello").unwrap();
        sheet.write(1, 2, 300).unwrap();
        sheet.write(1, 3, 4.0).unwrap();
        workbook.save(&path.0).unwrap();

        let expected = Sample {
            timestamp_ms: 300,
            voltage_v: 4.0,
            power_w: 6.0,
            ..Sample::default()
        };
        assert_eq!(read(&path.0).unwrap(), [expected]);
    }

    #[test]
    fn rejects_unusable_input() {
        let path = TempPath::new("xlsx");
        rust_xlsxwriter::Workbook::new().save(&path.0).unwrap();
        assert!(read(&path.0).is_err());
        assert!(Format::from_path(Path::new("data.txt")).is_err());
        assert!(Format::from_path(Path::new("DATA.CSV")).is_ok());
    }
}
