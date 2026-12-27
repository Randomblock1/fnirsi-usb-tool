# Changelog

Notable changes to this project. The format follows
[Keep a Changelog](https://keepachangelog.com/).

## Unreleased

### Added

- Bluetooth: D+/D− voltages, in the GUI, the CLI, and exports. The meter was
  sending them all along. *Decoding is based on
  [OpenFNB58](https://github.com/yeckel/OpenFNB58) and has not been checked
  against a meter's display yet.*
- FNB-C2 listed as supported. It identifies itself as an FNB58 and speaks the
  same protocol
  ([hardware-tested elsewhere](https://github.com/deadbeefcafe/fnirsi-usb-tool)).
- GUI: importing a file shows its last readings and totals in the status bar.
- `.ndjson` files can be imported in the GUI, not just converted with the CLI.
- Continuous integration on Linux, macOS, and Windows.

### Changed

- Drawing takes about the same time however long the recording is: 1–2 ms per
  frame with all plots open, even with 10 million samples.
- GUI: a stopped or failed connection returns to the Connect button on its own
  and keeps showing what went wrong. The connection type can't be changed while
  connected.
- GUI: the status bar reports whether an export succeeded.
- CLI: logs, including warnings, go to stderr.
- CLI: `flash` and `log --ble` exit with an error when there is no device.
- CLI: invalid `--duration`, `--rate`, and `--output` values are rejected before
  connecting.
- Bluetooth exports have `dp_v` and `dn_v` columns. GUI exports of Bluetooth
  recordings no longer have temperature and raw columns full of zeros.
- `fnirsi-protocol`: `csv_utils` is now `files`, with one `read`, one `write`,
  and a streaming `Writer` for all formats. `stream` has the timestamping,
  downsampling, and energy/capacity code that the CLI and GUI used to duplicate.
  `UsbDevice::next_packet` replaces the separate read and keep-alive calls.

### Fixed

- **Lost recordings:** unplugging the meter, or any other error, while logging
  to XLSX or Parquet discarded everything recorded.
- **Lost recordings:** XLSX files failed to save beyond 1,048,575 samples (under
  three hours at 100 Hz). They continue on additional sheets now.
- CLI: `log` mixed log messages into the data on stdout, corrupting piped CSV
  and JSON Lines.
- CLI: piping into e.g. `head` ended in a panic.
- CLI: timestamps could overlap or repeat between USB packets.
- Bluetooth: readings split across two notifications were dropped.
- Bluetooth on macOS: connecting picked whichever Bluetooth device came first,
  because macOS doesn't reveal device addresses.
- Bluetooth: an error while connecting left the meter connected and unavailable.
- GUI: pauses weren't visible as gaps once a recording was longer than about a
  minute.
- GUI: closing the window or disconnecting could take 5 s, and reconnecting
  could collide with the previous connection.
- GUI: hovering showed the next reading rather than the nearest.
- Missing or rejected USB data shows up as a gap in time instead of shortening
  the recording.
- Corrupt `.cfn` files could crash the program by requesting absurd amounts of
  memory. Files without a power channel read as 0 W.
- Firmware versions are parsed correctly from file names with other "v"s in them.

## 0.1.0

Initial version.
