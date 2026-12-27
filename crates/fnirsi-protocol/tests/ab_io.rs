//! A/B benchmark: XLSX import throughput.
//! Run with: `cargo test -p fnirsi-protocol --release --test ab_io -- --ignored --nocapture`

use fnirsi_protocol::files::{self, Format};
use fnirsi_protocol::{Sample, Transport};

#[test]
#[ignore = "A/B benchmark"]
#[allow(clippy::cast_precision_loss)]
fn ab_read_xlsx_50k() {
    let samples = (0..50_000_u32).map(|i| Sample {
        timestamp_ms: u64::from(i) * 10,
        voltage_v: (i % 100) as f32 / 1000.0,
        current_a: 1.0,
        power_w: 5.0,
        dp_v: 2.9,
        dn_v: 0.1,
        temp_c: 25.0,
        raw_voltage: 500_000,
        raw_current: 100_000,
    });
    let path = std::env::temp_dir().join(format!("fnirsi-ab-io-{}.xlsx", std::process::id()));
    files::write(&path, Format::Xlsx, Transport::Usb, samples).unwrap();

    let mut total = std::time::Duration::ZERO;
    let iters = 5;
    for _ in 0..iters {
        let start = std::time::Instant::now();
        assert_eq!(files::read(&path).unwrap().len(), 50_000);
        total += start.elapsed();
    }
    let _ = std::fs::remove_file(&path);
    println!(
        "AB_RESULT read_xlsx_50k: {:.1} ms/read",
        total.as_secs_f64() * 1000.0 / f64::from(iters)
    );
}
