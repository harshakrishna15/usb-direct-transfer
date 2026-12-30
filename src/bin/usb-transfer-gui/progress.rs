//! One place to read the phase, progress and time remaining for a transfer.
use super::{
    Desktop, OTHER_COMPUTER, Pairing, Progress, RATE_STALE_AFTER,
    appearance::{Icon, draw_icon, emphasis},
    size,
};
use eframe::egui::{self, RichText, Stroke, Ui, Vec2};
use std::time::Instant;
use usb_direct_transfer::PreparationProgress;

struct Status {
    title: String,
    detail: String,
    indicator: Indicator,
}

enum Indicator {
    Waiting,
    Busy,
    Stopping,
    Bytes { done: u64, total: u64 },
}

impl Desktop {
    pub(super) fn active_transfer_ui(&mut self, ui: &mut Ui, available: f32) {
        let status = self.transfer_status(ui);
        let compact = available < 280.;
        let diameter = if compact { 78. } else { 106. };
        ui.vertical_centered(|ui| {
            ui.add_space(((available - diameter - 143.) / 2.).max(4.));
            status.indicator.draw(ui, diameter);
            ui.add_space(if compact { 3. } else { 10. });
            ui.label(emphasis(status.title).size(if compact { 19. } else { 22. }));
            if !status.detail.is_empty() {
                ui.label(RichText::new(status.detail).weak());
            }
            ui.add_space(if compact { 5. } else { 14. });
            if !matches!(self.pairing, Pairing::Disconnecting)
                && ui
                    .add(egui::Button::new("Cancel transfer").min_size(egui::vec2(142., 36.)))
                    .on_hover_text("Stop this transfer and disconnect.")
                    .clicked()
            {
                self.cancel_transfer();
            }
        });
    }

    fn transfer_status(&self, ui: &Ui) -> Status {
        if matches!(self.pairing, Pairing::Disconnecting) {
            return Status {
                title: "Stopping transfer…".into(),
                detail: String::new(),
                indicator: Indicator::Stopping,
            };
        }
        if let Some(progress) = &self.progress {
            return progress.status(ui);
        }
        if self.awaiting_approval && !self.receiving {
            return Status {
                title: "Waiting for approval".into(),
                detail: format!("Accept the transfer on {OTHER_COMPUTER} to start sending."),
                indicator: Indicator::Waiting,
            };
        }
        let phase = if self.receiving {
            self.download_preparation
        } else {
            self.preparation
        };
        let mut title = if self.receiving {
            "Preparing to receive"
        } else {
            "Preparing to send"
        };
        let (indicator, detail) = match phase {
            Some(
                PreparationProgress::Checking { done, total }
                | PreparationProgress::CheckingSaved { done, total },
            ) if total > 0 => {
                title = if matches!(phase, Some(PreparationProgress::CheckingSaved { .. })) {
                    "Checking saved progress"
                } else {
                    "Checking files"
                };
                (
                    Indicator::Bytes { done, total },
                    format!("{} of {}", size(done), size(total)),
                )
            }
            Some(PreparationProgress::Scanning { files, bytes }) if files > 0 => {
                let unit = if files == 1 { "file" } else { "files" };
                (
                    Indicator::Busy,
                    format!("{files} {unit} found  ·  {}", size(bytes)),
                )
            }
            _ => (Indicator::Busy, String::new()),
        };
        Status {
            title: title.into(),
            detail,
            indicator,
        }
    }
}

impl Progress {
    fn status(&self, ui: &Ui) -> Status {
        let now = Instant::now();
        let remaining = self.total.saturating_sub(self.done);
        let mut detail = format!("{} of {}", size(self.done), size(self.total));
        let title = if remaining == 0 {
            "Finishing transfer".into()
        } else {
            let mut title = if self.receiving {
                format!("Receiving from {OTHER_COMPUTER}")
            } else {
                format!("Sending to {OTHER_COMPUTER}")
            };
            if let Some(rate) = self.rate(now) {
                ui.ctx().request_repaint_after(
                    RATE_STALE_AFTER.saturating_sub(now.duration_since(self.sampled_at)),
                );
                let seconds = (remaining as f64 / rate).ceil() as u64;
                title.push_str(&format!("  ·  {} left", duration_label(seconds)));
                detail.push_str(&format!("  ·  {}/s", size(rate as u64)));
            }
            title
        };
        Status {
            title,
            detail,
            indicator: Indicator::Bytes {
                done: self.done,
                total: self.total,
            },
        }
    }
}

impl Indicator {
    fn draw(&self, ui: &mut Ui, diameter: f32) {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(diameter), egui::Sense::hover());
        let center = rect.center();
        let radius = diameter * 0.5 - 4.;
        let accent = ui.visuals().hyperlink_color;
        let track = ui.visuals().faint_bg_color;
        let painter = ui.painter();
        match *self {
            Self::Waiting | Self::Stopping => {
                let icon = if matches!(self, Self::Waiting) {
                    Icon::History
                } else {
                    Icon::Close
                };
                painter.circle_filled(center, radius, track);
                draw_icon(ui, icon, rect.shrink(diameter * 0.27), accent);
            }
            Self::Busy => {
                egui::Spinner::new()
                    .size(diameter - 10.)
                    .color(accent)
                    .paint_at(ui, rect.shrink(5.));
            }
            Self::Bytes { done, total } => {
                let percent = if done >= total {
                    100
                } else {
                    u128::from(done) * 100 / u128::from(total)
                };
                let label = format!("{percent}%");
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::ProgressIndicator, true, &label)
                });
                let width = (diameter * 0.075).round();
                painter.circle_stroke(center, radius, Stroke::new(width, track));
                if done > 0 || total == 0 {
                    let fraction = if done >= total {
                        1.
                    } else {
                        (done as f64 / total as f64) as f32
                    };
                    let n = (fraction * 128.).ceil().max(1.) as usize;
                    let point =
                        |t| center + Vec2::angled(std::f32::consts::TAU * (t - 0.25)) * radius;
                    let arc = (0..=n)
                        .map(|i| point(fraction * i as f32 / n as f32))
                        .collect();
                    painter.add(egui::Shape::line(arc, Stroke::new(width, accent)));
                    for t in [0., fraction] {
                        painter.circle_filled(point(t), width / 2., accent);
                    }
                }
                let mut font = egui::TextStyle::Heading.resolve(ui.style());
                font.size = diameter * 0.24;
                painter.text(
                    center,
                    egui::Align2::CENTER_CENTER,
                    label,
                    font,
                    ui.visuals().text_color(),
                );
            }
        }
    }
}

fn duration_label(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{}h {}m", seconds / 3600, seconds / 60 % 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}
