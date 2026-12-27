//! Drawing the recorded measurements.

use crate::history::{Channel, History};
use eframe::egui;
use egui::Color32;
use egui_plot::{Line, MarkerShape, Plot, PlotPoints, PlotUi, Points};

/// Detail of decimated lines (bigger = more detail, slower).
const POINTS_PER_PIXEL: f32 = 8.0;

/// Which plots to show.
#[derive(Clone, Copy, Debug)]
pub struct PlotConfig {
    pub voltage: bool,
    /// Show D+ and D− in the voltage plot.
    pub d_lines: bool,
    pub current: bool,
    pub power: bool,
    pub temperature: bool,
    pub energy: bool,
    pub capacity: bool,
}

impl PlotConfig {
    const fn shows(self, channel: Channel) -> bool {
        match channel {
            Channel::Voltage => self.voltage,
            Channel::DPlus | Channel::DMinus => self.d_lines,
            Channel::Current => self.current,
            Channel::Power => self.power,
            Channel::Temperature => self.temperature,
            Channel::Energy => self.energy,
            Channel::Capacity => self.capacity,
        }
    }
}

/// One plot, showing one channel (except that D+ and D− join the voltage).
struct Panel {
    channel: Channel,
    title: &'static str,
    unit: &'static str,
    color: Color32,
}

const PANELS: [Panel; 6] = [
    Panel {
        channel: Channel::Voltage,
        title: "Voltage",
        unit: "V",
        color: Color32::from_rgb(100, 180, 255),
    },
    Panel {
        channel: Channel::Current,
        title: "Current",
        unit: "A",
        color: Color32::from_rgb(255, 100, 100),
    },
    Panel {
        channel: Channel::Power,
        title: "Power",
        unit: "W",
        color: Color32::from_rgb(255, 180, 80),
    },
    Panel {
        channel: Channel::Temperature,
        title: "Temperature",
        unit: "°C",
        color: Color32::from_rgb(100, 220, 100),
    },
    Panel {
        channel: Channel::Energy,
        title: "Energy",
        unit: "Wh",
        color: Color32::from_rgb(220, 220, 100),
    },
    Panel {
        channel: Channel::Capacity,
        title: "Capacity",
        unit: "mAh",
        color: Color32::from_rgb(200, 100, 220),
    },
];

/// Draw all enabled plots in a responsive grid layout.
///
/// Changing `view` resets zoom and pan. With `lod`, lines are decimated to what
/// the screen can show.
pub fn show(ui: &mut egui::Ui, history: &History, config: PlotConfig, lod: bool, view: u64) {
    let panels: Vec<_> = PANELS
        .iter()
        .filter(|panel| config.shows(panel.channel))
        .collect();
    if panels.is_empty() {
        return;
    }

    let columns = if panels.len() > 2 { 2 } else { 1 };
    let rows = panels.len().div_ceil(columns);
    let cell = |available: f32, spacing: f32, count: usize| {
        ((available - spacing * (count - 1) as f32) / count as f32).max(100.0)
    };
    let available = ui.available_size();
    let spacing = ui.spacing().item_spacing;
    let size = egui::vec2(
        cell(available.x, spacing.x, columns),
        cell(available.y, spacing.y, rows),
    );
    let max_points = lod.then_some((size.x * POINTS_PER_PIXEL) as usize);

    ui.vertical(|ui| {
        for row in panels.chunks(columns) {
            ui.horizontal(|ui| {
                for panel in row {
                    show_panel(ui, history, panel, config.d_lines, size, max_points, view);
                }
            });
        }
    });
}

/// Draw a single plot with title overlay and hover tooltip.
fn show_panel(
    ui: &mut egui::Ui,
    history: &History,
    panel: &Panel,
    d_lines: bool,
    size: egui::Vec2,
    max_points: Option<usize>,
    view: u64,
) {
    let Panel {
        channel,
        title,
        unit,
        color,
    } = *panel;

    let response = Plot::new((title, view))
        .height(size.y)
        .width(size.x)
        .include_y(0.0)
        .include_y(0.1)
        .y_axis_label(unit)
        .show_axes([true, true])
        .set_margin_fraction(egui::Vec2::ZERO)
        .label_formatter(move |_, value| {
            if history.is_empty() {
                "No data".to_string()
            } else if let Some([x, y]) = history.nearest(channel, value.x) {
                format!("{title}: {y:.3} {unit}\nTime: {x:.3} s")
            } else {
                String::new()
            }
        })
        .show(ui, |plot_ui| {
            let mut line = |channel, name, color| {
                let time_range = visible_time_range(plot_ui);
                for segment in history.line(channel, max_points, time_range) {
                    let line = Line::new(name, PlotPoints::new(segment));
                    plot_ui.line(line.color(color).width(1.5_f32));
                }
            };
            line(channel, unit, color);
            if channel == Channel::Voltage && d_lines {
                line(Channel::DPlus, "D+", Color32::from_rgb(100, 255, 100));
                line(Channel::DMinus, "D−", Color32::from_rgb(100, 255, 255));
            }

            let pointer = plot_ui.ctx().input(|i| i.pointer.hover_pos());
            if pointer.is_some_and(|p| plot_ui.response().rect.contains(p))
                && let Some(pointer) = plot_ui.pointer_coordinate()
                && let Some(reading) = history.nearest(channel, pointer.x)
            {
                plot_ui.points(
                    Points::new("hover", vec![reading])
                        .radius(4.0_f32)
                        .color(Color32::WHITE)
                        .shape(MarkerShape::Circle),
                );
            }
        });

    // Overlay title with live value
    let title_text = history.latest(channel).map_or_else(
        || format!("{title}: No data"),
        |value| format!("{title}: {value:.3} {unit}"),
    );
    ui.painter().text(
        response.response.rect.right_top() + egui::vec2(-5.0, 2.0),
        egui::Align2::RIGHT_TOP,
        title_text,
        egui::FontId::proportional(13.0),
        color,
    );
}

/// The visible part of the time axis, unless it fits itself to the data.
fn visible_time_range(plot_ui: &PlotUi) -> Option<(f64, f64)> {
    let bounds = plot_ui.plot_bounds();
    (!plot_ui.auto_bounds().x && bounds.is_finite_x()).then(|| (bounds.min()[0], bounds.max()[0]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::tests::record;
    use std::time::Instant;

    /// Render full frames of all plots without a window.
    fn render(history: &History, frames: usize) -> usize {
        let config = PlotConfig {
            voltage: true,
            d_lines: true,
            current: true,
            power: true,
            temperature: true,
            energy: true,
            capacity: true,
        };
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut shapes = 0;
        for _ in 0..frames {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| show(ui, history, config, true, 0));
            });
            shapes = std::hint::black_box(output).shapes.len();
        }
        shapes
    }

    #[test]
    fn renders_with_and_without_data() {
        let mut history = History::new(5000);
        assert!(render(&history, 3) > 0);
        for n in 0..6000 {
            history.push(record(n));
        }
        history.push_gap(60_000);
        assert!(render(&history, 3) > 0);
    }

    #[test]
    #[ignore = "benchmark; run with --release -- --ignored --nocapture --test-threads=1"]
    fn ab_frame() {
        for (n, frames) in [
            (200_000, 100),
            (600_000, 50),
            (1_000_000, 50),
            (10_000_000, 30),
        ] {
            let mut history = History::new(n);
            for i in 0..n {
                history.push(record(i));
            }
            render(&history, 3);
            let start = Instant::now();
            render(&history, frames);
            let ms = start.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            println!("AB_RESULT frame_{n}: {ms:.3} ms/frame");
        }
    }
}
