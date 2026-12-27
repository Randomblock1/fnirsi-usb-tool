use crate::history::{History, Record};
use crate::plots::{self, PlotConfig};
use crate::reader::{self, Message, Stream};
use eframe::egui;
use fnirsi_protocol::files::{self, Format};
use fnirsi_protocol::stream::{Downsampler, Totals};
use fnirsi_protocol::{DeviceInfo, Sample, Transport};
use std::path::Path;
use std::sync::mpsc::TryRecvError;
use std::thread::JoinHandle;
use std::time::Duration;

const APP_TITLE: &str = "FNIRSI Power Meter";

/// Buffer size presets as `(max_samples, display_label)`.
const BUFFER_PRESETS: &[(usize, &str)] = &[
    (100_000 / History::BYTES_PER_RECORD, "100 KB"),
    (500_000 / History::BYTES_PER_RECORD, "500 KB"),
    (1_000_000 / History::BYTES_PER_RECORD, "1 MB"),
    (10_000_000 / History::BYTES_PER_RECORD, "10 MB"),
    (50_000_000 / History::BYTES_PER_RECORD, "50 MB"),
    (100_000_000 / History::BYTES_PER_RECORD, "100 MB"),
    (500_000_000 / History::BYTES_PER_RECORD, "500 MB"),
    (1_000_000_000 / History::BYTES_PER_RECORD, "1 GB"),
];
/// 10 MB.
const DEFAULT_BUFFER_PRESET: usize = 3;

/// Selectable sample rates, as fractions of the transport's native rate.
const RATE_DIVIDERS: [u32; 6] = [1, 2, 5, 10, 50, 100];

/// Main application state.
pub struct FnirsiApp {
    /// The current stream, from connecting until it stops.
    stream: Option<Stream>,
    /// Set once the stream's device is connected.
    device_info: Option<DeviceInfo>,
    /// The last reader thread started. It outlives `stream` while it disconnects.
    reader: Option<JoinHandle<()>>,
    /// Whether the window is waiting for the reader before it closes.
    shutting_down: bool,

    history: History,
    /// Where the data in `history` came from.
    source: Transport,
    latest: Option<Sample>,
    totals: Totals,
    downsampler: Downsampler,
    paused: bool,
    /// Timestamp (ms) of the latest sample received.
    recording_ms: u64,
    /// Timestamp (ms) from which the duration limit counts.
    duration_start_ms: u64,
    /// Incremented to reset the plots' zoom and pan.
    view: u64,

    status: String,
    selected_transport: Transport,
    validate_crc: bool,
    /// Index into `BUFFER_PRESETS`.
    buffer_preset: usize,
    /// One of `RATE_DIVIDERS`.
    rate_divider: u32,
    plot_config: PlotConfig,
    lod_enabled: bool,
    circular_buffer: bool,
    /// Raw text the user types into the duration-limit field (e.g. "30s", "5m").
    duration_input: String,
    /// Parsed `duration_input`: pause after this long.
    duration_limit: Option<Duration>,
    /// Whether the export-format dialog is open.
    show_export_dialog: bool,
    /// Currently selected export format in the dialog.
    export_format: Format,
    /// Name of the imported file on display, shown in the window title and
    /// reused as the default export name.
    imported_file: Option<String>,
    /// Last native window title applied to avoid redundant viewport commands.
    last_window_title: String,
}

impl Default for FnirsiApp {
    fn default() -> Self {
        Self {
            stream: None,
            device_info: None,
            reader: None,
            shutting_down: false,
            history: History::new(BUFFER_PRESETS[DEFAULT_BUFFER_PRESET].0),
            source: Transport::Usb,
            latest: None,
            totals: Totals::default(),
            downsampler: Downsampler::default(),
            paused: false,
            recording_ms: 0,
            duration_start_ms: 0,
            view: 0,
            status: "Disconnected".to_string(),
            selected_transport: Transport::Usb,
            validate_crc: true,
            buffer_preset: DEFAULT_BUFFER_PRESET,
            rate_divider: 1,
            plot_config: PlotConfig {
                voltage: true,
                d_lines: false,
                current: true,
                power: true,
                temperature: true,
                energy: false,
                capacity: false,
            },
            lod_enabled: true,
            circular_buffer: false,
            duration_input: String::new(),
            duration_limit: None,
            show_export_dialog: false,
            export_format: Format::default(),
            imported_file: None,
            last_window_title: APP_TITLE.to_string(),
        }
    }
}

impl FnirsiApp {
    fn sync_window_title(&mut self, ctx: &egui::Context) {
        let title = self.imported_file.as_ref().map_or_else(
            || APP_TITLE.to_string(),
            |name| format!("{APP_TITLE} - {name}"),
        );
        if title != self.last_window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_window_title = title;
        }
    }

    const fn selected_capacity(&self) -> usize {
        BUFFER_PRESETS[self.buffer_preset].0
    }

    /// Connect to a device and start the background reader thread.
    fn connect(&mut self) {
        self.reset();
        self.latest = None;
        self.paused = false;
        self.recording_ms = 0;
        self.duration_start_ms = 0;
        self.source = self.selected_transport;
        self.status = "Connecting...".to_string();

        let (stream, reader) = reader::start(self.source, self.validate_crc, self.reader.take());
        self.stream = Some(stream);
        self.reader = Some(reader);
    }

    /// Stop the stream. The reader thread finishes disconnecting on its own.
    fn disconnect(&mut self) {
        self.stopped("Disconnected".to_string());
    }

    fn stopped(&mut self, status: String) {
        self.stream = None;
        self.device_info = None;
        self.status = status;
    }

    /// Clear all recorded data and totals.
    fn reset(&mut self) {
        self.history.clear();
        self.history.set_capacity(self.selected_capacity());
        self.totals = Totals::default();
        self.downsampler = Downsampler::default();
        self.duration_start_ms = self.recording_ms;
        self.imported_file = None;
        self.view += 1;
    }

    /// Export the recorded samples in the specified format via a save dialog.
    fn export(&mut self, format: Format) {
        let stem = self
            .imported_file
            .as_ref()
            .and_then(|name| Path::new(name).file_stem()?.to_str())
            .unwrap_or("fnirsi_log");
        let Some(path) = rfd::FileDialog::new()
            .set_title(format.label())
            .add_filter(format.label(), &[format.extension()])
            .set_file_name(format!("{stem}.{}", format.extension()))
            .save_file()
        else {
            return;
        };

        self.status = match files::write(&path, format, self.source, self.history.samples()) {
            Ok(count) => {
                tracing::info!("Exported {count} samples to {path:?}");
                format!("Exported {count} samples to {}", path.display())
            }
            Err(e) => {
                tracing::error!("Export failed: {e:#}");
                format!("Export error: {e:#}")
            }
        };
    }

    /// Pick a recording and show it, disconnecting if necessary.
    fn import(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Import Data File")
            .add_filter("Data files", files::READABLE_EXTENSIONS)
            .pick_file()
        else {
            return;
        };

        match files::read(&path) {
            Ok(samples) => {
                tracing::info!("Imported {} samples from {path:?}", samples.len());
                self.disconnect();
                self.load(samples);
                self.imported_file = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned());
                self.status = format!("Imported: {}", path.display());
            }
            Err(e) => {
                tracing::error!("Import failed: {e:#}");
                self.status = format!("Import error: {e:#}");
            }
        }
    }

    /// Replace the recorded data, whatever its size.
    fn load(&mut self, mut samples: Vec<Sample>) {
        self.reset();
        self.source = Transport::Usb; // show and export every column
        self.history
            .set_capacity(samples.len().max(self.selected_capacity()));
        self.history.reserve(samples.len());
        // Lookups by time need sorted records, but a file can contain anything.
        samples.sort_by_key(|s| s.timestamp_ms);
        for sample in &samples {
            self.totals.add(sample);
            self.history.push(self.record(*sample));
        }
        self.latest = samples.last().copied();
        self.recording_ms = self.latest.map_or(0, |s| s.timestamp_ms);
    }

    fn record(&self, sample: Sample) -> Record {
        Record {
            sample,
            energy_wh: self.totals.energy_wh() as f32,
            capacity_mah: self.totals.capacity_mah() as f32,
        }
    }

    /// Handle everything the reader thread sent since the last frame.
    fn process_messages(&mut self) {
        while let Some(stream) = &self.stream {
            let message = match stream.messages.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    Message::Stopped(Err(anyhow::anyhow!("The reader thread crashed")))
                }
            };
            match message {
                Message::Status(status) => self.status = status,
                Message::Connected(info) => {
                    self.status = format!("Connected: {}", info.device_type);
                    self.device_info = Some(info);
                }
                Message::Sample(sample) => self.process_sample(sample),
                Message::Stopped(Ok(())) => self.disconnect(),
                Message::Stopped(Err(e)) => {
                    tracing::error!("Stream stopped: {e:#}");
                    self.stopped(format!("Error: {e:#}"));
                }
            }
        }
    }

    /// Record a live sample, unless paused.
    fn process_sample(&mut self, sample: Sample) {
        self.latest = Some(sample);
        self.recording_ms = sample.timestamp_ms;

        // Check the limit against the sample's timestamp so that it triggers on
        // the first sample over it rather than on the next repaint.
        let elapsed_ms = sample.timestamp_ms.saturating_sub(self.duration_start_ms);
        if !self.paused
            && let Some(limit) = self.duration_limit
        {
            if u128::from(elapsed_ms) >= limit.as_millis() {
                tracing::info!("Duration limit reached ({limit:?}), pausing.");
                self.pause();
                self.status = format!("Duration elapsed ({}), paused.", self.duration_input.trim());
            } else {
                self.status = recording_status(elapsed_ms, limit);
            }
        }

        if self.paused {
            self.totals.skip_to(&sample);
            return;
        }
        self.totals.add(&sample);
        if self.downsampler.keep(1.0 / f64::from(self.rate_divider)) && self.has_room() {
            self.history.push(self.record(sample));
        }
    }

    fn has_room(&self) -> bool {
        self.circular_buffer || !self.history.is_full()
    }

    fn pause(&mut self) {
        self.paused = true;
        // Break the plot lines here.
        if self.has_room() && !self.history.is_empty() {
            self.history.push_gap(self.recording_ms);
        }
    }

    fn toggle_pause(&mut self) {
        if self.paused {
            self.paused = false;
            self.duration_start_ms = self.recording_ms;
            self.status = self.duration_limit.map_or_else(
                || "Recording...".to_string(),
                |limit| recording_status(0, limit),
            );
        } else {
            self.pause();
            let progress = self.status.replace("Recording... ", "");
            self.status = format!("Paused (at {progress})");
        }
    }

    fn top_panel(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("FNIRSI Power Meter");
                ui.separator();

                ui.add_enabled_ui(self.stream.is_none(), |ui| {
                    egui::ComboBox::from_id_salt("connection_mode")
                        .width(0.0)
                        .selected_text(self.selected_transport.to_string())
                        .show_ui(ui, |ui| {
                            for transport in [Transport::Usb, Transport::Bluetooth] {
                                ui.selectable_value(
                                    &mut self.selected_transport,
                                    transport,
                                    transport.to_string(),
                                );
                            }
                        })
                        .response
                        .on_hover_text("Select connection interface");
                });

                // Connect / Disconnect
                if self.device_info.is_some() {
                    if ui
                        .button("⏹ Disconnect")
                        .on_hover_text("Disconnect from the device and stop streaming")
                        .clicked()
                    {
                        self.disconnect();
                    }

                    let pause_text = if self.paused {
                        "▶ Resume"
                    } else {
                        "⏸ Pause"
                    };
                    if ui
                        .button(pause_text)
                        .on_hover_text(
                            "Pause or resume the live graph (data is ignored while paused)",
                        )
                        .clicked()
                    {
                        self.toggle_pause();
                    }
                } else if self.stream.is_some() {
                    if ui
                        .button(format!("⏹ {}", self.status))
                        .on_hover_text("Cancel connection attempt")
                        .clicked()
                    {
                        self.disconnect();
                    }
                } else if ui
                    .button("▶ Connect")
                    .on_hover_text(
                        "Connect to the first available FNIRSI device and start streaming",
                    )
                    .clicked()
                {
                    self.connect();
                }

                if ui
                    .button("🔄 Reset")
                    .on_hover_text("Clear all plots and reset energy/capacity accumulators")
                    .clicked()
                {
                    self.reset();
                }

                ui.checkbox(&mut self.validate_crc, "CRC").on_hover_text(
                    "Validate CRC-8 checksums on incoming packets.\nRejects corrupted data.",
                );

                ui.separator();

                let current_label = BUFFER_PRESETS[self.buffer_preset].1;
                egui::ComboBox::from_id_salt("buffer_size")
                    .width(0.0)
                    .selected_text(current_label)
                    .show_ui(ui, |ui| {
                        for (i, (_, label)) in BUFFER_PRESETS.iter().enumerate() {
                            if ui
                                .selectable_value(&mut self.buffer_preset, i, *label)
                                .changed()
                                && self.imported_file.is_none()
                            {
                                self.history.set_capacity(self.selected_capacity());
                            }
                        }
                    })
                    .response
                    .on_hover_text("Number of samples to keep in the plot buffer");

                ui.checkbox(&mut self.circular_buffer, "Circular")
                    .on_hover_text("If unchecked, stops recording when the plot buffer is full");
                ui.checkbox(&mut self.lod_enabled, "LOD").on_hover_text(
                    "Use zoom-aware min/max decimation to improve rendering performance for large datasets. Disable to always draw the full buffer.",
                );

                // Sample rate selector
                let base_rate = self.selected_transport.sample_rate_hz();
                egui::ComboBox::from_id_salt("sample_rate")
                    .width(0.0)
                    .selected_text(format_rate(base_rate / f64::from(self.rate_divider)))
                    .show_ui(ui, |ui| {
                        for divider in RATE_DIVIDERS {
                            ui.selectable_value(
                                &mut self.rate_divider,
                                divider,
                                format_rate(base_rate / f64::from(divider)),
                            );
                        }
                    })
                    .response
                    .on_hover_text("Plotting and logging sample rate (downsampling level)");

                // Duration limit input
                ui.label("⏱").on_hover_text(
                    "Stop after duration (e.g. 30 or 30s = 30 sec, 5m, 2h). Leave blank to run indefinitely.",
                );
                let dur_edit = egui::TextEdit::singleline(&mut self.duration_input)
                    .desired_width(48.0)
                    .hint_text("∞ s");
                let dur_response = ui.add(dur_edit);
                if dur_response.changed() {
                    self.duration_limit = parse_duration_str(&self.duration_input);
                }
                if dur_response.hovered() {
                    ui.ctx().clone().output_mut(|o| {
                        o.cursor_icon = egui::CursorIcon::Text;
                    });
                }
                // Paint a coloured outline: green = valid, red = invalid, none = empty.
                if !self.duration_input.trim().is_empty() {
                    let stroke_color = if self.duration_limit.is_some() {
                        egui::Color32::from_rgb(80, 200, 80)
                    } else {
                        egui::Color32::from_rgb(220, 60, 60)
                    };
                    ui.painter().rect_stroke(
                        dur_response.rect,
                        egui::CornerRadius::same(3),
                        egui::Stroke::new(2.0_f32, stroke_color),
                        egui::StrokeKind::Outside,
                    );
                }
                dur_response.on_hover_text("Auto-pause after this duration (e.g. 30s, 5m, 2h 10m 7s). Leave blank to run indefinitely.");

                ui.separator();

                let button_response = ui.button("📈 Show/Hide Graphs");
                egui::Popup::menu(&button_response)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        let mut toggle = |b: &mut bool, label: &str, tooltip: &str| {
                            ui.checkbox(b, label).on_hover_text(tooltip);
                        };

                        toggle(&mut self.plot_config.voltage, "Voltage (V)", "Show Voltage Plot");
                        toggle(
                            &mut self.plot_config.d_lines,
                            "D+/D− Lines",
                            "Show D+/D− Data Lines on Voltage Plot",
                        );
                        toggle(&mut self.plot_config.current, "Current (A)", "Show Current Plot");
                        toggle(&mut self.plot_config.power, "Power (W)", "Show Power Plot");
                        toggle(
                            &mut self.plot_config.temperature,
                            "Temperature (°C)",
                            "Show Temperature Plot",
                        );
                        toggle(&mut self.plot_config.energy, "Energy (Wh)", "Show Energy Plot");
                        toggle(
                            &mut self.plot_config.capacity,
                            "Capacity (mAh)",
                            "Show Capacity Plot",
                        );
                    });

                ui.separator();

                // Export / import buttons.
                if ui
                    .button("💾 Export")
                    .on_hover_text("Export buffered samples (choose format)")
                    .clicked()
                    && !self.history.is_empty()
                {
                    self.show_export_dialog = true;
                }
                if ui
                    .button("📂 Import")
                    .on_hover_text(
                        "Import a recording and view it interactively (disconnects device)",
                    )
                    .clicked()
                {
                    self.import();
                }
            });
        });
    }

    /// Bottom panel: live readings and memory info.
    fn status_bar(&self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_panel").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let color = if self.device_info.is_some() {
                    egui::Color32::LIGHT_GREEN
                } else {
                    ui.visuals().text_color()
                };
                let status = ui.label(egui::RichText::new(&self.status).strong().color(color));
                if let Some(info) = &self.device_info {
                    status.on_hover_text(info.to_string());
                }
                ui.separator();

                if let Some(sample) = &self.latest {
                    self.readings(ui, sample);
                }
                ui.separator();

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (text, explanation) = self.buffer_usage();
                    ui.label(egui::RichText::new(text).monospace().weak())
                        .on_hover_text(explanation);
                });
            });
        });
    }

    fn readings(&self, ui: &mut egui::Ui, s: &Sample) {
        let mut readings = vec![
            ("V", s.voltage_v, "V"),
            ("I", s.current_a, "A"),
            ("P", s.power_w, "W"),
            ("D+", s.dp_v, "V"),
            ("D−", s.dn_v, "V"),
        ];
        if self.source == Transport::Usb {
            readings.push(("T", s.temp_c, "°C"));
        }
        for (name, value, unit) in readings {
            let text = format!("{name}: {value:.3} {unit}");
            ui.label(egui::RichText::new(text).monospace());
            ui.separator();
        }
        let totals = format!(
            "E: {:.3} Wh  C: {:.1} mAh",
            self.totals.energy_wh(),
            self.totals.capacity_mah(),
        );
        ui.label(egui::RichText::new(totals).monospace());
    }

    /// Buffer usage and what it means.
    fn buffer_usage(&self) -> (String, &'static str) {
        let count = self.history.len();
        let memory = format_bytes(self.history.memory_bytes());
        if self.imported_file.is_some() {
            return (
                format!("{count} ({memory})"),
                "Total samples loaded (est. memory)",
            );
        }
        let capacity = self.history.capacity();
        let rate = self.selected_transport.sample_rate_hz() / f64::from(self.rate_divider);
        let elapsed = format_elapsed(self.recording_ms / 1000);
        let max = format_max_duration(capacity as f64 / rate);
        (
            format!("{count}/{capacity} ({memory}, {elapsed} / {max} max)"),
            "Samples in buffer / capacity (est. memory, elapsed / max duration)",
        )
    }

    /// Export format dialog (modal window).
    fn export_dialog(&mut self, ctx: &egui::Context) {
        let mut chosen = None;
        egui::Window::new("Export Data")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("Choose export format:");
                ui.add_space(6.0);
                for &format in Format::ALL {
                    ui.radio_value(&mut self.export_format, format, format.label());
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("📥 Export").clicked() {
                        chosen = Some(self.export_format);
                        self.show_export_dialog = false;
                    }
                    if ui.button("Cancel").clicked() {
                        self.show_export_dialog = false;
                    }
                });
            });
        if let Some(format) = chosen {
            self.export(format);
        }
    }

    /// Keep the window open until the reader thread has disconnected, or the
    /// meter would stay unavailable. Returns whether we are shutting down.
    fn shut_down_gracefully(&mut self, ctx: &egui::Context) -> bool {
        let is_reading = self.reader.as_ref().is_some_and(|r| !r.is_finished());
        if ctx.input(|i| i.viewport().close_requested()) && is_reading {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.shutting_down {
                self.shutting_down = true;
                self.disconnect();
            }
        }
        if !self.shutting_down {
            return false;
        }

        if is_reading {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(egui::RichText::new("Disconnecting...").heading());
                });
            });
            ctx.request_repaint_after(Duration::from_millis(50));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        true
    }
}

impl eframe::App for FnirsiApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.disconnect();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.shut_down_gracefully(ctx) {
            return;
        }

        self.process_messages();
        self.sync_window_title(ctx);

        // Repaint periodically while a stream is active, otherwise only when the
        // user does something. Go slower when paused, as only the readings change.
        if self.stream.is_some() {
            let interval = if self.paused { 200 } else { 50 };
            ctx.request_repaint_after(Duration::from_millis(interval));
        }

        self.top_panel(ctx);
        self.status_bar(ctx);
        if self.show_export_dialog {
            self.export_dialog(ctx);
        }
        controls_hint(ctx);

        let mut frame = egui::Frame::central_panel(ctx.style().as_ref());
        frame.inner_margin.bottom = 0;
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            let mut config = self.plot_config;
            config.temperature &= self.source == Transport::Usb;
            plots::show(ui, &self.history, config, self.lod_enabled, self.view);
        });
    }
}

/// Controls hint, below the plots and above the status bar.
fn controls_hint(ctx: &egui::Context) {
    egui::TopBottomPanel::bottom("controls_hint")
        .show_separator_line(false)
        .show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.label(
                    egui::RichText::new(
                        "Controls: Scroll (+shift horizontal) • Ctrl+Scroll to zoom • Drag to pan • Right click drag to zoom to area • Double-click to reset",
                    )
                    .size(13.5),
                );
            });
        });
}

fn recording_status(elapsed_ms: u64, limit: Duration) -> String {
    let elapsed = elapsed_ms as f64 / 1000.0;
    format!("Recording... {elapsed:.1}s / {:.1}s", limit.as_secs_f64())
}

fn format_rate(hz: f64) -> String {
    if hz >= 1.0 {
        format!("{hz:.0} Hz")
    } else {
        format!("{hz:.2} Hz")
    }
}

fn format_bytes(bytes: usize) -> String {
    let b = bytes as f64;
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", b / 1e3),
        _ => format!("{:.1} MB", b / 1e6),
    }
}

/// Elapsed time in whole seconds, e.g. "1h 2m 3s".
fn format_elapsed(s: u64) -> String {
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        3600..86400 => format!("{}h {}m {}s", s / 3600, s % 3600 / 60, s % 60),
        _ => format!("{}d {}h", s / 86400, s % 86400 / 3600),
    }
}

/// An approximate duration in its largest unit, e.g. "1.5h".
fn format_max_duration(s: f64) -> String {
    if s < 60.0 {
        format!("{s:.0}s")
    } else if s < 3600.0 {
        format!("{:.1}m", s / 60.0)
    } else if s < 86400.0 {
        format!("{:.1}h", s / 3600.0)
    } else {
        format!("{:.1}d", s / 86400.0)
    }
}

/// Parse a human duration string (e.g. "30", "30s", "5m", "1m 30s", "1h 5m 20s")
/// using the `humantime` crate. Returns `None` if the string is empty or invalid.
/// A bare number with no alphabetic characters is treated as seconds (e.g. "30" → "30s").
fn parse_duration_str(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // If the string contains no letters, treat it as a number of seconds.
    if s.chars().any(char::is_alphabetic) {
        humantime::parse_duration(s).ok()
    } else {
        let with_unit = format!("{s}s");
        humantime::parse_duration(&with_unit).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Channel;

    /// 5 V, 1 A, every 10 ms.
    fn feed(app: &mut FnirsiApp, sample_numbers: std::ops::Range<u64>) {
        for n in sample_numbers {
            app.process_sample(sample(n * 10));
        }
    }

    fn sample(timestamp_ms: u64) -> Sample {
        Sample {
            timestamp_ms,
            voltage_v: 5.0,
            current_a: 1.0,
            power_w: 5.0,
            ..Sample::default()
        }
    }

    fn times(app: &FnirsiApp) -> Vec<u64> {
        app.history.samples().map(|s| s.timestamp_ms).collect()
    }

    #[test]
    fn live_samples_accumulate() {
        let mut app = FnirsiApp::default();
        feed(&mut app, 0..101);
        assert_eq!(app.history.len(), 101);
        assert_eq!(app.recording_ms, 1000);
        assert!((app.totals.energy_wh() * 3600.0 - 5.0).abs() < 1e-9);
    }

    #[test]
    fn pausing_excludes_samples_and_breaks_the_line() {
        let mut app = FnirsiApp::default();
        feed(&mut app, 0..11);
        app.toggle_pause();
        feed(&mut app, 11..1000);
        assert_eq!(app.history.samples().count(), 11);
        app.toggle_pause();
        feed(&mut app, 1000..1010);
        assert_eq!(app.history.samples().count(), 21);
        assert_eq!(app.history.line(Channel::Voltage, None, None).len(), 2);
        // 100 ms before and after, nothing for the time paused.
        assert!((app.totals.energy_wh() * 3600.0 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn duration_limit_pauses_and_restarts_on_resume() {
        let mut app = FnirsiApp {
            duration_limit: Some(Duration::from_millis(500)),
            ..Default::default()
        };
        feed(&mut app, 0..200);
        assert!(app.paused);
        assert_eq!(app.history.samples().count(), 50);
        app.toggle_pause();
        feed(&mut app, 200..210);
        assert!(!app.paused);
        feed(&mut app, 210..400);
        assert!(app.paused);
        assert_eq!(times(&app).last(), Some(&2480));
    }

    #[test]
    fn rate_changes_apply_immediately() {
        let mut app = FnirsiApp {
            rate_divider: 100,
            ..Default::default()
        };
        feed(&mut app, 0..150);
        assert_eq!(times(&app), [0, 1000]);
        app.rate_divider = 1;
        feed(&mut app, 150..160);
        assert!(app.history.len() >= 11);
    }

    #[test]
    fn a_full_buffer_stops_or_wraps() {
        for (circular, expected) in [(false, 0), (true, 100)] {
            let mut app = FnirsiApp::default();
            app.history.set_capacity(10);
            app.circular_buffer = circular;
            feed(&mut app, 0..20);
            app.pause();
            assert_eq!(app.history.len(), 10);
            // The gap takes up a place in the circular buffer.
            assert_eq!(times(&app)[0], if circular { expected + 10 } else { 0 });
        }
    }

    #[test]
    fn imports_ignore_the_buffer_size_and_sort_by_time() {
        let mut app = FnirsiApp {
            buffer_preset: 0,
            ..Default::default()
        };
        let count = app.selected_capacity() as u64 + 500;
        app.load((0..count).rev().map(|n| sample(n * 10)).collect());
        assert_eq!(app.history.len() as u64, count);
        assert!(times(&app).is_sorted());
        assert!(app.totals.energy_wh() > 0.0);

        // Starting over applies the buffer size again.
        app.reset();
        assert_eq!(app.history.capacity(), app.selected_capacity());
    }

    #[test]
    fn a_failed_stream_keeps_its_error_and_allows_reconnecting() {
        let (tx, stream) = reader::test_stream();
        let mut app = FnirsiApp {
            stream: Some(stream),
            ..Default::default()
        };
        tx.send(Message::Sample(sample(0))).unwrap();
        tx.send(Message::Stopped(Err(anyhow::anyhow!("unplugged"))))
            .unwrap();
        app.process_messages();
        assert_eq!(app.status, "Error: unplugged");
        assert!(app.stream.is_none());
        assert_eq!(app.history.len(), 1);
    }

    #[test]
    fn formats() {
        assert_eq!(format_elapsed(59), "59s");
        assert_eq!(format_elapsed(3725), "1h 2m 5s");
        assert_eq!(format_elapsed(90_000), "1d 1h");
        assert_eq!(format_max_duration(5400.0), "1.5h");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_500_000), "1.5 MB");
        assert_eq!(format_rate(0.1), "0.10 Hz");
        assert_eq!(parse_duration_str("30"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration_str("1m 30s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration_str("soon"), None);
    }
}
