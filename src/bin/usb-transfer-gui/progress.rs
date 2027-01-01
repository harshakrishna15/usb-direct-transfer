//! Overall transfer progress and optional speed and path details.
use super::{
    Desktop, FileProgress, Pairing, Progress, SourceKind, TITLE, TransferInfo,
    appearance::{Icon, bar_color, emphasis, file_icon, icon, icon_button},
    display_name, size,
    view::{file_label, item_count},
};
use eframe::egui::{self, Align, Layout, Ui, vec2};
use std::time::{Duration, Instant};
use usb_direct_transfer::PreparationProgress;

const EXPANDED_HEIGHT: f32 = 400.;

impl Desktop {
    pub(super) fn update_title(&self, ctx: &egui::Context) {
        let title = match &self.progress {
            Some(progress) if !matches!(self.pairing, Pairing::Disconnecting) => {
                format!(
                    "{} done – {TITLE}",
                    percentage(progress.done, progress.total)
                )
            }
            _ => TITLE.to_owned(),
        };
        if ctx.input(|i| i.viewport().title.as_deref() != Some(&title)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    fn toggle_transfer_details(&mut self, ctx: &egui::Context) {
        let Some(progress) = &mut self.progress else {
            return;
        };
        progress.details_open = !progress.details_open;
        let size = ctx.content_rect().size();
        if progress.details_open && size.y < EXPANDED_HEIGHT && resizable(ctx) {
            self.collapsed_height = Some(size.y);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(
                size.x,
                EXPANDED_HEIGHT,
            )));
        }
        ctx.request_repaint();
    }

    pub(super) fn restore_transfer_height(&mut self, ctx: &egui::Context) {
        if !self.progress.as_ref().is_some_and(|p| p.details_open)
            && let Some(height) = self.collapsed_height.take()
        {
            // Leave manual resizes alone, including changes made in Settings or Queue.
            let size = ctx.content_rect().size();
            if (size.y - EXPANDED_HEIGHT).abs() < 1. && resizable(ctx) {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(size.x, height)));
            }
        }
    }

    pub(super) fn active_transfer_ui(&mut self, ui: &mut Ui, available: f32) {
        let stopping = matches!(self.pairing, Pairing::Disconnecting);
        let waiting = self.awaiting_approval && !self.receiving;
        let phase = if self.receiving {
            self.download_preparation
        } else {
            self.preparation
        };
        let progress = self.progress.as_ref();
        let status = if stopping {
            "Stopping transfer…"
        } else if let Some(progress) = progress {
            if progress.done >= progress.total {
                "Finishing transfer"
            } else if progress.receiving {
                "Receiving"
            } else {
                "Sending"
            }
        } else if waiting {
            "Waiting for approval"
        } else {
            match phase {
                Some(PreparationProgress::CheckingSaved { .. }) => "Checking existing files",
                Some(PreparationProgress::Checking { .. }) => "Checking files",
                _ if self.receiving => "Preparing to receive",
                _ => "Preparing to send",
            }
        };
        let bytes = progress.map(|p| (p.done, p.total)).or(match phase {
            Some(
                PreparationProgress::Checking { done, total }
                | PreparationProgress::CheckingSaved { done, total },
            ) if !waiting && total > 0 => Some((done, total)),
            _ => None,
        });
        let file = progress.and_then(|p| p.file.as_ref());
        let batch = self.active_batch.as_ref();
        let now = progress
            .filter(|p| p.done >= p.total)
            .map_or_else(Instant::now, |p| p.sampled_at);
        if progress.is_some_and(|p| p.done < p.total) && !stopping {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }

        let expanded = progress.is_some_and(|p| p.details_open);
        let short = available < 132. || (expanded && available < 250.);
        let bottom = ui.cursor().top() + available - 2.;
        let button_height = if short { 27. } else { 32. };
        let footer = bottom - button_height - if short { 5. } else { 10. };
        ui.spacing_mut().item_spacing.y = 0.;
        ui.spacing_mut().interact_size.y = 18.;
        ui.add_space(if short { 2. } else { 10. });
        egui::Sides::new()
            .height(if short { 24. } else { 28. })
            .shrink_left()
            .show(
                ui,
                |ui| {
                    if waiting {
                        icon(ui, Icon::Clock, 18., ui.visuals().weak_text_color());
                    } else if bytes.is_none() && !stopping {
                        ui.add(egui::Spinner::new().size(18.).color(bar_color(ui)));
                    } else if let Some(file) = file {
                        file_icon(ui, &file.path, SourceKind::File);
                    }
                    ui.label(emphasis(status).size(16.));
                    self.transfer_name(ui, file);
                },
                |ui| {
                    if let Some((done, total)) = bytes {
                        ui.label(emphasis(percentage(done, total)).size(20.));
                    }
                },
            );
        ui.add_space(if short { 5. } else { 10. });
        if let Some((done, total)) = bytes {
            progress_bar(ui, done, total, if short { 9. } else { 12. });
            // If a tiled window can't grow, leave room for the graph and actions.
            if !expanded || available >= 170. {
                ui.add_space(if short { 4. } else { 8. });
                let eta = progress.filter(|_| !stopping).and_then(|p| p.eta(now));
                transfer_summary(ui, done, total, file, eta);
            }
        } else if waiting {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!("Accept on {} to start", self.peer_label())).weak(),
                )
                .truncate(),
            );
        } else if let Some(PreparationProgress::Scanning { files, bytes }) = phase {
            let unit = if files == 1 { "file" } else { "files" };
            ui.weak(format!("{files} {unit} · {}", size(bytes)));
        } else if let Some(batch) = batch {
            ui.weak(size(batch.bytes));
        }

        if let Some(progress) = progress.filter(|p| p.details_open) {
            let room = footer - ui.cursor().top();
            let show_paths = room >= 170. && batch.is_some();
            let padding = if short { 4. } else { 12. };
            ui.add_space(padding);
            progress.speed_ui(
                ui,
                now,
                room - 2. * padding - if show_paths { 58. } else { 0. },
            );
            if let Some(batch) = batch.filter(|_| show_paths) {
                ui.add_space(8.);
                location(
                    ui,
                    25.,
                    "From",
                    &batch.source(file),
                    progress.receiving.then_some(batch.peer_name.as_str()),
                );
                location(
                    ui,
                    25.,
                    "To",
                    batch.destination.as_deref().unwrap_or_default(),
                    (!progress.receiving).then_some(batch.peer_name.as_str()),
                );
            }
        }

        ui.add_space((footer - ui.cursor().top()).max(0.));
        ui.add(egui::Separator::default().spacing(1.));
        ui.add_space(if short { 4. } else { 9. });
        let (toggle, cancel) = egui::Sides::new().height(button_height).show(
            ui,
            |ui| {
                if progress.is_none() || stopping {
                    return false;
                }
                let (glyph, label) = if expanded {
                    (Icon::ChevronUp, "Fewer details")
                } else {
                    (Icon::ChevronDown, "More details")
                };
                ui.spacing_mut().button_padding.x = 2.;
                let button = icon_button(ui, glyph, label, vec2(0., button_height), false);
                ui.ctx()
                    .accesskit_node_builder(button.id, |node| node.set_expanded(expanded));
                button.clicked()
            },
            |ui| {
                ui.add_enabled_ui(!stopping, |ui| {
                    icon_button(
                        ui,
                        Icon::Stop,
                        "Cancel transfer",
                        vec2(0., button_height),
                        true,
                    )
                })
                .inner
                .on_hover_text("Stop this transfer and disconnect.")
                .clicked()
            },
        );
        if toggle {
            self.toggle_transfer_details(ui.ctx());
        } else if cancel {
            self.cancel_transfer();
        }
    }

    fn transfer_name(&self, ui: &mut Ui, file: Option<&FileProgress>) {
        if let Some(file) = file {
            let name = file.path.rsplit('/').next().unwrap_or(&file.path);
            file_label(ui, name).on_hover_ui(|ui| {
                ui.label(&file.path);
                if file.count > 1 {
                    ui.weak(format!(
                        "File {} of {} · {}",
                        file.number,
                        file.count,
                        amounts(file.done, file.total)
                    ));
                }
            });
        } else if let Some(batch) = &self.active_batch {
            if let [item] = batch.items.as_slice() {
                file_label(ui, &item.name);
            } else {
                ui.weak(item_count(batch.items.len()));
            }
        } else if self.offered.len() == 1 {
            if let Some((path, _)) = self.offered.first() {
                file_label(ui, &display_name(path)).on_hover_text(path.display().to_string());
            }
        } else if self.sending() {
            ui.weak(item_count(self.offered.len()));
        }
    }
}

fn transfer_summary(
    ui: &mut Ui,
    done: u64,
    total: u64,
    file: Option<&FileProgress>,
    eta: Option<String>,
) {
    egui::Sides::new()
        .height(20.)
        .shrink_left()
        .truncate()
        .show(
            ui,
            |ui| {
                ui.weak(amounts(done, total));
                if let Some(file) = file.filter(|f| f.count > 1) {
                    if ui.available_width() >= 154. {
                        ui.weak(format!("·  File {} of {}", file.number, file.count));
                    } else if ui.available_width() >= 105. {
                        ui.small(format!("·  {} / {}", file.number, file.count));
                    }
                }
            },
            |ui| {
                if let Some(eta) = eta {
                    ui.label(eta);
                }
            },
        );
}

fn resizable(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().maximized != Some(true) && i.viewport().fullscreen != Some(true))
}

impl TransferInfo {
    fn source(&self, file: Option<&FileProgress>) -> String {
        let (index, path) = if let Some(file) = file {
            (file.root, file.path.as_str())
        } else if self.items.len() == 1 {
            (0, self.items[0].name.as_str())
        } else {
            return item_count(self.items.len());
        };
        match self
            .items
            .get(index)
            .and_then(|item| item.parent.as_deref())
        {
            Some(parent) if !parent.is_empty() => {
                format!("{}/{path}", parent.trim_end_matches('/'))
            }
            _ => path.into(),
        }
    }
}

pub(super) fn location(ui: &mut Ui, height: f32, label: &str, path: &str, remote: Option<&str>) {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), height),
        Layout::left_to_right(Align::Center),
        |ui| {
            let glyph = if label == "From" {
                Icon::FolderOut
            } else {
                Icon::FolderIn
            };
            icon(ui, glyph, 18., ui.visuals().weak_text_color());
            ui.set_min_height(height);
            ui.allocate_ui_with_layout(
                vec2(35., height),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_min_width(35.);
                    ui.weak(label);
                },
            );
            if let Some(name) = remote {
                let width = ui.available_width() * if path.is_empty() { 1. } else { 0.45 };
                ui.scope(|ui| {
                    ui.set_max_width(width);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(name).color(ui.visuals().hyperlink_color),
                        )
                        .truncate(),
                    );
                });
            }
            if !path.is_empty() {
                file_label(ui, path).on_hover_text(path);
            }
        },
    );
}

impl Progress {
    fn eta(&self, now: Instant) -> Option<String> {
        let remaining = self.total.saturating_sub(self.done);
        let rate = self.rate(now).filter(|_| remaining > 0)?;
        let seconds = (remaining as f64 / rate).ceil() as u64;
        Some(format!("{} left", duration_label(seconds)))
    }
}

fn amounts(done: u64, total: u64) -> String {
    format!("{} of {}", size(done), size(total))
}

fn percentage(done: u64, total: u64) -> String {
    if done >= total {
        "100%".into()
    } else {
        let tenths = u128::from(done) * 1000 / u128::from(total);
        format!("{}.{}%", tenths / 10, tenths % 10)
    }
}

fn fraction(done: u64, total: u64) -> f32 {
    if done >= total {
        1.
    } else {
        (done as f64 / total as f64) as f32
    }
}

fn progress_bar(ui: &mut Ui, done: u64, total: u64, height: f32) {
    let (track, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), egui::Sense::hover());
    let progress = fraction(done, total);
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(
            egui::WidgetType::ProgressIndicator,
            true,
            "Overall progress",
        );
        info.value = Some(f64::from(progress) * 100.);
        info
    });
    response.on_hover_text(amounts(done, total));
    ui.painter().rect_filled(
        track,
        3.,
        ui.visuals().widgets.noninteractive.bg_stroke.color,
    );
    if progress > 0. {
        // Clip the very same rounded rectangle, including at 0% and 100%.
        let filled = track.with_max_x(track.left() + track.width() * progress);
        ui.painter_at(filled).rect_filled(track, 3., bar_color(ui));
    }
}

pub(super) fn duration_label(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{}h {}m", seconds / 3600, seconds / 60 % 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}
