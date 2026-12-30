use super::appearance::{
    Icon, draw_icon, drop_outline, emphasis, file_icon, icon, icon_button, icon_only,
    primary_style, success_color,
};
use super::{
    Desktop, OTHER_COMPUTER, Page, Pairing, Pick, Preview, SourceKind, TransferResult,
    display_name, nonempty, size,
};
use eframe::egui::{
    self, Align, AtomExt as _, Color32, Frame, Layout, RichText, Stroke, TextStyle, Ui, vec2,
};
use std::time::Duration;
use usb_direct_transfer::{CheckState, ConnectionReport, LinkStatus};

const ROW: f32 = 48.;
const CONTENT_WIDTH: f32 = 660.0;
const FILES: egui::KeyboardShortcut =
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::O);
const FOLDERS: egui::KeyboardShortcut = egui::KeyboardShortcut::new(
    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
    egui::Key::O,
);
const CHOOSE_WIDTH: f32 = 158.;
const PAIRING_HINT_DELAY: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Detail {
    SavedTransfers,
    Connection,
    ManualPairing,
    Remembered,
    TransferResult,
}

impl Detail {
    fn title(self) -> &'static str {
        match self {
            Self::SavedTransfers => "Interrupted transfers",
            Self::Connection => "Connection diagnostics",
            Self::ManualPairing => "Pairing mode",
            Self::Remembered => "Remembered computer",
            Self::TransferResult => "Renamed and skipped items",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DiagnosticsTab {
    Overview,
    Activity,
    Hardware,
}

impl Desktop {
    pub(super) fn draw(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let comparing = matches!(self.pairing, Pairing::Compare(_));
        let compact = ctx.content_rect().width() < 500.0;
        let margin = if compact { 16 } else { 24 };
        if !comparing && self.detail.is_none() && !self.picker.is_open() {
            let open_settings =
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Comma));
            if open_settings {
                self.page = Page::Settings;
            } else if self.page == Page::Settings
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.close_settings();
            }
        }

        let mut insets = egui::Margin::symmetric(margin, 0);
        if !comparing {
            insets.top = if compact { 14 } else { 20 };
        }
        insets.bottom = if compact { 14 } else { 18 };
        let panel = Frame::central_panel(&ctx.style()).inner_margin(insets);
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            // Use a single background and measure the header before scrolling.
            // Its height can change as the status wraps or the window resizes.
            if !comparing {
                column(ui, |ui| self.toolbar_ui(ui));
                ui.add_space(f32::from(insets.top) - ui.spacing().item_spacing.y);
            }
            let height = ui.available_height();
            egui::ScrollArea::vertical()
                .id_salt((self.page, comparing, self.incoming.is_some()))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    column(ui, |ui| {
                        if comparing {
                            self.pairing_code_ui(ui, height);
                            return;
                        }
                        let bottom = ui.cursor().top() + height;
                        self.error_ui(ui);
                        if self.page == Page::Settings {
                            self.settings_ui(ui, frame);
                        } else if self.incoming.is_some() {
                            self.incoming_ui(ui, frame, bottom);
                        } else if self.sending() || self.receiving {
                            self.active_transfer_ui(ui, bottom - ui.cursor().top());
                        } else {
                            self.send_ui(ui, frame, bottom);
                        }
                    });
                });
        });
        self.detail_ui(ctx);
    }

    fn close_settings(&mut self) {
        self.page = Page::Transfers;
        self.confirm_discard = None;
    }

    fn toolbar_ui(&mut self, ui: &mut Ui) {
        if self.page == Page::Settings {
            ui.horizontal(|ui| {
                let back = match (ui.available_width() < 368., self.incoming.is_some()) {
                    (true, true) => "Back (1)",
                    (false, true) => "Transfers (1)",
                    (_, false) => "Transfers",
                };
                let button = icon_button(ui, Icon::Back, back, vec2(0., 36.), false)
                    .on_hover_text("Back to transfers (Esc)");
                if button.clicked() {
                    self.close_settings();
                }
                // Keep the centered heading's hit area clear of the back button.
                let title = ui.max_rect().shrink2(vec2(button.rect.width(), 0.));
                ui.place(
                    title,
                    egui::Label::new(RichText::new("Settings").heading()).truncate(),
                );
            });
            return;
        }
        if let Pairing::Searching(started) = self.pairing
            && let Some(delay) = PAIRING_HINT_DELAY.checked_sub(started.elapsed())
        {
            ui.ctx().request_repaint_after(delay);
        }
        let active = self.active_transport.map_or("Cable", |kind| kind.label());
        let detected = self.detected_link();
        let (title, hint, action) = match &self.pairing {
            Pairing::Idle if !self.options().automatic() => (
                "Manual pairing".into(),
                "Ready to connect using your settings.",
                Some("Connect"),
            ),
            Pairing::Idle if let Some(kind) = detected => (
                format!("{} detected", kind.label()),
                "Open the app on both computers.",
                Some("Connect"),
            ),
            Pairing::Idle if self.connection.is_none() => (
                "Checking the cable…".into(),
                "Looking for a direct connection.",
                None,
            ),
            Pairing::Idle => (
                format!("Waiting for {OTHER_COMPUTER}"),
                "Open both apps and connect the USB cable.",
                None,
            ),
            Pairing::Preparing(LinkStatus::Authorizing) => (
                "Allow USB access".into(),
                "Approve usb-ncm in Ubuntu’s permission dialog.",
                Some("Cancel"),
            ),
            Pairing::Preparing(LinkStatus::Waiting) => (
                "Waiting for a cable".into(),
                "Connect both computers with a data cable.",
                Some("Cancel"),
            ),
            Pairing::Preparing(state) => (
                state.to_string(),
                "Keep your Mac awake and unlocked.",
                Some("Cancel"),
            ),
            Pairing::PortBusy => (
                "Pairing port in use".into(),
                "Close other copies of this app.",
                Some("Cancel"),
            ),
            Pairing::Searching(started) if started.elapsed() >= PAIRING_HINT_DELAY => (
                format!("Waiting for {OTHER_COMPUTER}"),
                "Keep the app open on both computers.",
                Some("Cancel"),
            ),
            Pairing::Searching(_) => (
                format!("Connecting to {OTHER_COMPUTER}…"),
                active,
                Some("Cancel"),
            ),
            Pairing::WaitingForConfirmation => (
                "Waiting for confirmation".into(),
                "Confirm the code on the other computer.",
                Some("Cancel"),
            ),
            Pairing::Paired => (
                format!("{OTHER_COMPUTER} connected"),
                active,
                (!self.sending() && !self.receiving && self.incoming.is_none())
                    .then_some("Disconnect"),
            ),
            Pairing::Disconnecting => ("Disconnecting…".into(), "Closing this connection.", None),
            Pairing::Compare(_) => return,
        };
        let paired = matches!(self.pairing, Pairing::Paired);
        let compact = ui.available_width() < 385.0;
        let ((), (settings, clicked)) = egui::Sides::new().height(44.0).shrink_left().show(
            ui,
            |ui| {
                if !compact {
                    let (rect, _) = ui.allocate_exact_size(vec2(44., 44.), egui::Sense::hover());
                    let accent = ui.visuals().hyperlink_color;
                    let status = match self.pairing {
                        Pairing::Paired => Color32::from_rgb(24, 177, 120),
                        Pairing::Idle if detected.is_none() => Color32::from_rgb(141, 153, 176),
                        _ => accent,
                    };
                    ui.painter()
                        .rect_filled(rect, 12, ui.visuals().faint_bg_color);
                    draw_icon(ui, Icon::Computer, rect.shrink(9.), accent);
                    ui.painter().circle(
                        rect.right_bottom() - vec2(4., 5.),
                        6.,
                        status,
                        Stroke::new(2.0_f32, ui.visuals().panel_fill),
                    );
                    ui.add_space(4.);
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.;
                    ui.label(emphasis(title).size(if compact { 15. } else { 17. }));
                    let subtitle = if paired {
                        if compact {
                            format!("{hint} · Encrypted")
                        } else {
                            format!("{hint}  ·  Encrypted")
                        }
                    } else {
                        hint.into()
                    };
                    let size = if paired && compact { 12. } else { 13. };
                    ui.add(egui::Label::new(RichText::new(subtitle).size(size).weak()).wrap());
                });
            },
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.;
                ui.spacing_mut().button_padding.x = if compact { 6. } else { 10. };
                let settings = icon_only(ui, Icon::Settings, "Settings", 36.).clicked();
                let clicked = match action {
                    Some("Connect") => primary_button(ui, "Connect", true).clicked(),
                    Some(label) => quiet_button(ui, label).clicked(),
                    None => false,
                };
                (settings, clicked)
            },
        );
        if settings {
            self.page = Page::Settings;
        }
        if clicked {
            if matches!(self.pairing, Pairing::Idle) {
                self.begin();
            } else {
                self.request_disconnect();
            }
        }
    }

    fn pairing_code_ui(&mut self, ui: &mut Ui, height: f32) {
        let Pairing::Compare(code) = &self.pairing else {
            return;
        };
        let (matched, differs) = ui
            .vertical_centered(|ui| {
                let caption = centered_caption(
                    ui,
                    "Confirm on both computers if the codes are identical.",
                    ui.visuals().text_color(),
                );
                ui.add_space(centered_padding(
                    height,
                    204.0 + caption.size().y - ui.text_style_height(&TextStyle::Body),
                ));
                heading(
                    ui,
                    if self.replacing {
                        "Different computer detected"
                    } else {
                        "Compare the pairing code"
                    },
                );
                ui.label(caption);
                ui.add_space(12.0);
                ui.add(
                    egui::Label::new(RichText::new(code).monospace().size(24.0)).selectable(true),
                );
                ui.add_space(12.0);
                if let Some(remember) = &mut self.remember_choice {
                    let label = if self.replacing {
                        "Replace the previously remembered computer"
                    } else {
                        "Remember this computer and reconnect automatically"
                    };
                    ui.checkbox(remember, label);
                } else {
                    ui.weak("This pairing is for the current session only.");
                }
                ui.add_space(8.0);
                let button_width = 122.0;
                let row_width = 2.0 * button_width + ui.spacing().item_spacing.x;
                ui.allocate_ui_with_layout(
                    vec2(row_width, 36.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        (
                            primary_button_with_width(ui, "Codes match", true, button_width)
                                .clicked(),
                            ui.add(
                                egui::Button::new("Codes differ")
                                    .min_size(vec2(button_width, 36.0)),
                            )
                            .clicked(),
                        )
                    },
                )
                .inner
            })
            .inner;
        if matched || differs {
            self.confirm_pairing(matched);
        }
    }

    fn detected_link(&self) -> Option<super::Transport> {
        let report = self.connection.as_ref()?;
        report
            .preferred()
            .map(|link| link.transport)
            .or(report.detected_usb)
    }

    fn send_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame, bottom: f32) {
        if self.detail.is_none() && !self.picker.is_open() {
            // Test the more specific shortcut first. egui accepts extra Shift.
            let shortcut = ui.input_mut(|input| {
                if input.consume_shortcut(&FOLDERS) {
                    Some(Pick::Folders)
                } else if input.consume_shortcut(&FILES) {
                    Some(Pick::Files)
                } else {
                    None
                }
            });
            if let Some(kind) = shortcut {
                self.open_picker(frame, kind);
            }
        }

        let dragging = ui.input(|input| !input.raw.hovered_files.is_empty());
        if !self.queued.is_empty() {
            self.transfer_result_banner(ui);
            self.review_ui(ui, frame, bottom, dragging);
            return;
        }

        let available = bottom - ui.cursor().top();
        let height = (available - 54.).clamp(176., 460.);
        if available > height + 54. {
            ui.add_space((available - height - 54.) / 2.);
        }
        self.drop_area(ui, frame, height, dragging);
        ui.add_space(6.);
        if self.result.is_some() {
            self.transfer_result_banner(ui);
        } else if !self.remembered
            && self.store.is_some()
            && self.options().automatic()
            && matches!(
                self.pairing,
                Pairing::Idle | Pairing::Preparing(_) | Pairing::Searching(_)
            )
        {
            ui.vertical_centered(|ui| {
                ui.add_space(8.);
                ui.label(
                    RichText::new(format!(
                        "The first {OTHER_COMPUTER} you connect will be remembered."
                    ))
                    .weak()
                    .small(),
                );
            });
        } else {
            self.save_folder_ui(ui, frame);
        }
    }

    fn drop_area(&mut self, ui: &mut Ui, frame: &eframe::Frame, height: f32, dragging: bool) {
        let width = ui.available_width();
        let stack = width < 344.;
        let (rect, _) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
        drop_outline(ui, rect, dragging);
        let actions = if stack { 90. } else { 40. };
        let image_height = (height - actions - 98.).clamp(0., 116.);
        let image_height = if image_height < 52. { 0. } else { image_height };
        let content = image_height + 52. + actions;
        let ui = &mut ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(Layout::top_down(Align::Center)),
        );
        ui.add_space(((height - content) / 2.).max(0.));
        if image_height > 0. {
            let size = vec2(image_height * 1.375, image_height);
            ui.image((self.artwork.id(), size));
        }
        let title = if dragging {
            "Release to add items"
        } else {
            "Drop files or folders here"
        };
        ui.label(emphasis(title).size(if width >= 400. { 23. } else { 19. }));
        ui.add_space(10.);
        if stack {
            self.source_buttons(ui, frame, false);
        } else {
            let row = 2. * CHOOSE_WIDTH + ui.spacing().item_spacing.x;
            ui.allocate_ui_with_layout(
                vec2(row, 40.),
                Layout::left_to_right(Align::Center),
                |ui| {
                    self.source_buttons(ui, frame, false);
                },
            );
        }
    }

    fn source_buttons(&mut self, ui: &mut Ui, frame: &eframe::Frame, adding: bool) {
        let (files, folders) = if adding {
            ("Add files", "Add folders")
        } else {
            ("Choose files", "Choose folders")
        };
        ui.add_enabled_ui(!self.picker.is_open(), |ui| {
            let mut choices = [
                (Pick::Files, Icon::File, files, FILES),
                (Pick::Folders, Icon::Folder, folders, FOLDERS),
            ];
            if ui.layout().main_dir() == egui::Direction::RightToLeft {
                choices.reverse();
            }
            for (kind, glyph, label, shortcut) in choices {
                let button = ui
                    .scope(|ui| {
                        let (glyph, min_size) = if adding {
                            ui.spacing_mut().icon_spacing = 4.;
                            ui.spacing_mut().button_padding.x = 6.;
                            ui.visuals_mut().widgets.inactive.fg_stroke.color =
                                ui.visuals().hyperlink_color;
                            (Icon::Plus, vec2(0., 32.))
                        } else {
                            if kind == Pick::Files {
                                primary_style(ui);
                            }
                            (glyph, vec2(CHOOSE_WIDTH, 40.))
                        };
                        icon_button(ui, glyph, label, min_size, !adding)
                    })
                    .inner;
                if button
                    .on_hover_text(ui.ctx().format_shortcut(&shortcut))
                    .clicked()
                {
                    self.open_picker(frame, kind);
                }
            }
        });
    }

    fn review_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame, bottom: f32, dragging: bool) {
        let title = item_count(self.queued.len());
        let compact = ui.available_width() < 405.;
        let title = if compact {
            title
        } else {
            format!("{title} selected")
        };
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.label(emphasis(title).size(if compact { 15. } else { 17. }));
            },
            |ui| self.source_buttons(ui, frame, true),
        );
        let height = bottom - ui.cursor().top() - 56.;
        let mut remove = None;
        item_list(
            ui,
            "files-to-send",
            self.queued.len(),
            height,
            dragging,
            |ui, index| {
                let (path, item) = self.queued.get_index(index).unwrap();
                let name = display_name(path);
                let preview = item.preview.get().copied();
                let kind = match preview {
                    Some(Preview::File(_)) => SourceKind::File,
                    Some(Preview::Folder) => SourceKind::Folder,
                    None => item.kind,
                };
                let parent = path.parent().filter(|_| item.show_parent);
                let (_, clicked) = egui::Sides::new().height(ROW).shrink_left().show(
                    ui,
                    |ui| {
                        file_icon(ui, &name, kind);
                        if let Some(parent) = parent {
                            ui.vertical(|ui| {
                                ui.add_space(6.);
                                file_label(ui, &name, TextStyle::Body);
                                ui.add_space(2.);
                                file_label(ui, &parent.to_string_lossy(), TextStyle::Small);
                            })
                            .response
                        } else {
                            file_label(ui, &name, TextStyle::Body)
                        }
                        .on_hover_text(path.display().to_string());
                    },
                    |ui| {
                        let label = if parent.is_some() {
                            format!("Remove {}", path.display())
                        } else {
                            format!("Remove {name}")
                        };
                        let clicked = icon_only(ui, Icon::Close, &label, 32.).clicked();
                        if kind == SourceKind::Folder {
                            ui.label(RichText::new("Folder").weak().small());
                        } else if let Some(Preview::File(bytes)) = preview {
                            ui.label(RichText::new(size(bytes)).weak().small());
                        }
                        clicked
                    },
                );
                if clicked {
                    remove = Some(index);
                }
            },
        );
        if let Some(index) = remove {
            self.queued.shift_remove_index(index);
            self.mark_duplicate_names();
        }
        ui.add_space(6.);
        let ready = !self.queued.is_empty()
            && matches!(self.pairing, Pairing::Paired)
            && !self.picker.is_open();
        let (clear, send) = egui::Sides::new().height(42.).show(
            ui,
            |ui| self.queued.len() > 1 && quiet_button(ui, "Clear all").clicked(),
            |ui| {
                ui.add_enabled_ui(ready, |ui| {
                    primary_style(ui);
                    icon_button(
                        ui,
                        Icon::Right,
                        &format!("Send to {OTHER_COMPUTER}"),
                        vec2(155., 42.),
                        true,
                    )
                })
                .inner
                .on_disabled_hover_text("Connect both computers before sending.")
                .clicked()
            },
        );
        if clear {
            self.queued.clear();
        } else if send {
            self.send_selection();
        }
    }

    fn save_folder_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        let can_choose = !self.picker.is_open() && !self.receiving && !self.discarding;
        let name = self.destination.as_deref().map(display_name);
        if action_row(
            ui,
            Icon::Tray,
            "Save folder",
            Some(name.as_deref().unwrap_or("Choose folder")),
            can_choose,
        )
        .on_hover_ui(|ui| {
            ui.label("Choose where to save incoming files");
            if let Some(folder) = &self.destination {
                ui.weak(folder.display().to_string());
            }
        })
        .clicked()
        {
            self.open_picker(frame, Pick::Destination);
        }
    }

    fn incoming_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame, bottom: f32) {
        let Some(incoming) = &self.incoming else {
            return;
        };
        let summary = format!(
            "{}  ·  {}",
            item_count(incoming.names.len()),
            size(incoming.bytes)
        );
        egui::Sides::new().shrink_left().wrap().show(
            ui,
            |ui| ui.label(emphasis("Incoming transfer").size(17.)),
            |ui| ui.weak(summary),
        );
        let has_folder = self.destination.is_some();
        let controls = if has_folder { 104. } else { 56. };
        let height = bottom - ui.cursor().top() - controls;
        item_list(
            ui,
            "incoming-files",
            incoming.names.len(),
            height,
            false,
            |ui, index| {
                let name = &incoming.names[index];
                ui.horizontal_centered(|ui| {
                    file_icon(ui, name, SourceKind::Unspecified);
                    file_label(ui, name, TextStyle::Body).on_hover_text(name);
                });
            },
        );
        if has_folder {
            self.save_folder_ui(ui, frame);
        }
        ui.add_space(6.);
        let can_respond = !self.picker.is_open()
            && !self.receiving
            && !self.discarding
            && matches!(self.pairing, Pairing::Paired);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), 42.),
            Layout::right_to_left(Align::Center),
            |ui| {
                let label = if has_folder {
                    "Accept transfer"
                } else {
                    "Choose save folder…"
                };
                if ui
                    .add_enabled_ui(can_respond, |ui| {
                        primary_style(ui);
                        icon_button(
                            ui,
                            if has_folder { Icon::Tray } else { Icon::Folder },
                            label,
                            vec2(152., 42.),
                            true,
                        )
                    })
                    .inner
                    .clicked()
                {
                    if has_folder {
                        self.respond_to_transfer(true);
                    } else {
                        self.open_picker(frame, Pick::Destination);
                    }
                }
                if ui
                    .add_enabled(
                        can_respond,
                        egui::Button::new("Decline").frame_when_inactive(false),
                    )
                    .clicked()
                {
                    self.respond_to_transfer(false);
                }
                if self.receiving {
                    ui.spinner();
                }
            },
        );
    }

    fn transfer_result_banner(&mut self, ui: &mut Ui) {
        let Some(result) = &self.result else {
            return;
        };
        let compact = ui.available_width() < 405.;
        let (title, received, summary) = match result {
            TransferResult::Canceled => ("Transfer canceled", false, None),
            TransferResult::Completed { saved_to, summary } => {
                let title = match (saved_to.is_some(), compact) {
                    (true, true) => "Received",
                    (true, false) => "Transfer received",
                    (false, true) => "Sent",
                    (false, false) => "Transfer sent",
                };
                (title, saved_to.is_some(), Some(summary))
            }
        };
        let has_details = summary.is_some_and(|summary| {
            !summary.renamed.is_empty()
                || !summary.skipped.is_empty()
                || summary.additional_renamed > 0
                || summary.additional_skipped > 0
        });
        let (_, (dismiss, details, open_folder)) =
            egui::Sides::new().height(40.).shrink_left().wrap().show(
                ui,
                |ui| {
                    if summary.is_some() {
                        let color = success_color(ui);
                        icon(ui, Icon::Check, 18., color);
                        ui.colored_label(color, emphasis(title));
                    } else {
                        ui.weak(title);
                    }
                },
                |ui| {
                    if compact {
                        ui.spacing_mut().item_spacing.x = 3.;
                        ui.spacing_mut().button_padding.x = 5.;
                    }
                    let dismiss = icon_only(ui, Icon::Close, "Dismiss", 32.).clicked();
                    let open = received && quiet_button(ui, "Open folder").clicked();
                    let details = has_details
                        && quiet_button(ui, "Details")
                            .on_hover_text("Renamed and skipped items")
                            .clicked();
                    (dismiss, details, open)
                },
            );
        if details {
            self.detail = Some(Detail::TransferResult);
        } else if open_folder {
            self.open_received_folder(ui.ctx());
        } else if dismiss {
            self.result = None;
        }
    }

    fn error_ui(&mut self, ui: &mut Ui) {
        let Some(error) = &self.error else {
            return;
        };
        let message = if error.starts_with("No ready direct USB or Thunderbolt interface") {
            "Reconnect the cable, then check Connection diagnostics in Settings."
        } else if error == "The peer declined the batch." {
            "The other computer declined the transfer."
        } else if error == "The sender could not prepare the batch." {
            "The other computer couldn’t prepare the files."
        } else {
            error
        };
        let (_, dismiss) = egui::Sides::new().shrink_left().wrap().show(
            ui,
            |ui| ui.colored_label(ui.visuals().error_fg_color, message),
            |ui| icon_only(ui, Icon::Close, "Dismiss error", 32.).clicked(),
        );
        if dismiss {
            self.error = None;
        }
    }

    fn settings_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        settings_group(ui, "Receiving", |ui| {
            self.save_folder_ui(ui, frame);
            let saved = (!self.saved.is_empty() && !self.loading_pending)
                .then(|| self.saved.len().to_string());
            if action_row(
                ui,
                Icon::History,
                "Interrupted transfers",
                saved.as_deref(),
                true,
            )
            .clicked()
            {
                self.detail = Some(Detail::SavedTransfers);
            }
        });
        ui.add_space(14.0);
        settings_group(ui, "Connection", |ui| {
            if action_row(ui, Icon::Activity, "Connection diagnostics", None, true).clicked() {
                self.detail = Some(Detail::Connection);
            }
            if self.remembered || self.storage_error.is_some() {
                let name = if self.remembered {
                    OTHER_COMPUTER
                } else {
                    "Unavailable"
                };
                if action_row(ui, Icon::Computer, "Remembered computer", Some(name), true).clicked()
                {
                    self.detail = Some(Detail::Remembered);
                }
            }
            let pairing = if self.options().automatic() {
                "Automatic"
            } else {
                "Manual"
            };
            if action_row(ui, Icon::Sliders, "Pairing mode", Some(pairing), true).clicked() {
                self.detail = Some(Detail::ManualPairing);
            }
        });
    }

    fn detail_ui(&mut self, ctx: &egui::Context) {
        let Some(detail) = self.detail else {
            return;
        };
        let bounds = ctx.content_rect();
        let width = (bounds.width() - 60.0).min(640.0);
        let max_height = (bounds.height() - 144.0).clamp(168.0, 450.0);
        let height = match detail {
            Detail::Remembered => max_height.min(176.0),
            Detail::SavedTransfers if self.saved.is_empty() => max_height.min(110.0),
            Detail::ManualPairing => max_height.min(280.0),
            Detail::TransferResult => max_height.min(235.0),
            _ => max_height,
        };
        let modal = egui::Modal::new(egui::Id::new(("detail", detail)))
            .backdrop_color(dialog_backdrop(ctx))
            .frame(Frame::popup(&ctx.style()).inner_margin(16.0))
            .show(ctx, |ui| {
                ui.set_width(width);
                egui::Sides::new().shrink_left().wrap().show(
                    ui,
                    |ui| {
                        let size = if width < 360. { 16. } else { 19. };
                        ui.label(emphasis(detail.title()).size(size));
                    },
                    |ui| {
                        if quiet_button(ui, "Done").clicked() {
                            ui.close();
                        }
                    },
                );
                ui.separator();
                ui.allocate_ui_with_layout(
                    vec2(width, height),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_min_height(height);
                        match detail {
                            Detail::Connection => self.connection_help_ui(ui, height),
                            Detail::ManualPairing => {
                                detail_scroll("manual", height)
                                    .show(ui, |ui| self.manual_pairing_ui(ui));
                            }
                            Detail::Remembered => {
                                if let Some(error) = &self.storage_error {
                                    ui.colored_label(ui.visuals().error_fg_color, error);
                                } else {
                                    ui.label(format!("{OTHER_COMPUTER} can reconnect over USB or Thunderbolt while both apps are open."));
                                    ui.label("Incoming files still require your approval.");
                                }
                                ui.add_space(12.0);
                                if self.session.is_some() {
                                    ui.weak("Disconnect first to forget this computer.");
                                } else {
                                    ui.weak("Forget on both computers to start a new automatic pairing.");
                                    if ui.button("Forget computer").clicked() {
                                        self.forget_computer();
                                    }
                                }
                            }
                            Detail::SavedTransfers => self.saved_transfers_ui(ui, height),
                            Detail::TransferResult => self.transfer_result_ui(ui, height),
                        }
                    },
                );
            });
        // The centered area is positioned from its previous frame’s dimensions.
        // Recalculate it immediately if the window resized while the dialog was open.
        if modal.response.rect.center().distance(bounds.center()) > 1.0 {
            ctx.request_discard("Recenter settings dialog");
        }
        if modal.should_close() {
            self.detail = None;
            self.confirm_discard = None;
        }
    }

    fn transfer_result_ui(&self, ui: &mut Ui, height: f32) {
        if let Some(TransferResult::Completed { summary, .. }) = &self.result {
            if summary.additional_renamed > 0 {
                ui.weak(format!(
                    "More renamed items ({})",
                    summary.additional_renamed
                ));
            }
            if summary.additional_skipped > 0 {
                ui.weak(format!(
                    "More skipped items ({})",
                    summary.additional_skipped
                ));
            }
            if summary.additional_renamed > 0 || summary.additional_skipped > 0 {
                ui.weak("The receiving computer has the full list.");
            }
            let renamed = summary.renamed.len();
            let row_height = ui.text_style_height(&TextStyle::Body);
            detail_scroll("renamed-and-skipped", height.min(ui.available_height())).show_rows(
                ui,
                row_height,
                renamed + summary.skipped.len(),
                |ui, rows| {
                    for index in rows {
                        let line = if index < renamed {
                            format!("Renamed · {}", summary.renamed[index])
                        } else {
                            format!("Skipped · {}", summary.skipped[index - renamed])
                        };
                        detail_line(ui, &line);
                    }
                },
            );
        }
    }

    fn connection_help_ui(&mut self, ui: &mut Ui, height: f32) {
        let Some(report) = &self.connection else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking the cable…");
            });
            return;
        };
        ui.horizontal(|ui| {
            let compact = ui.available_width() < 344.;
            if compact {
                ui.spacing_mut().button_padding.x = 8.;
            }
            ui.selectable_value(
                &mut self.diagnostics_tab,
                DiagnosticsTab::Overview,
                "Overview",
            );
            ui.selectable_value(
                &mut self.diagnostics_tab,
                DiagnosticsTab::Activity,
                "Activity",
            );
            ui.selectable_value(
                &mut self.diagnostics_tab,
                DiagnosticsTab::Hardware,
                if compact {
                    "Hardware"
                } else {
                    "Hardware & kernel"
                },
            );
        });
        let list_height =
            height - 2.0 * (ui.spacing().interact_size.y + ui.spacing().item_spacing.y);
        let scroll = detail_scroll(self.diagnostics_tab, list_height);
        match self.diagnostics_tab {
            DiagnosticsTab::Overview => {
                scroll.show(ui, |ui| self.connection_overview_ui(ui, report));
            }
            DiagnosticsTab::Activity => {
                diagnostic_lines(ui, scroll.stick_to_bottom(true), &report.activity);
            }
            DiagnosticsTab::Hardware => diagnostic_lines(ui, scroll, &report.details),
        }
        self.copy_report_ui(ui, report);
    }

    fn connection_overview_ui(&self, ui: &mut Ui, report: &ConnectionReport) {
        ui.strong(&report.summary);
        for check in &report.checks {
            let color = match check.state {
                CheckState::Ready => success_color(ui),
                CheckState::Blocked => ui.visuals().error_fg_color,
                CheckState::Waiting => ui.visuals().warn_fg_color,
                CheckState::Unknown => ui.visuals().weak_text_color(),
            };
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(color, check.state.label());
                ui.label(RichText::new(check.name).strong());
                ui.label(&check.detail);
            });
        }
        if report.interfaces.iter().all(|interface| !interface.ready) {
            for step in &report.next_steps {
                ui.weak(format!("• {step}"));
            }
        }
        if let Some(detail) = &self.session_detail {
            ui.separator();
            ui.strong("Last connection message");
            ui.add(egui::Label::new(detail).selectable(true));
        }
    }

    fn copy_report_ui(&self, ui: &mut Ui, report: &ConnectionReport) {
        let copy_id = ui.id().with("copied-report");
        let now = ui.input(|input| input.time);
        let copied = ui
            .data(|data| data.get_temp::<f64>(copy_id))
            .is_some_and(|time| now - time < 2.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Copy report").clicked() {
                let mut text = report.text();
                if let Some(detail) = &self.session_detail {
                    text.push_str(&format!("\n\nLast connection message\n{detail}"));
                }
                ui.ctx().copy_text(text);
                ui.data_mut(|data| data.insert_temp(copy_id, now));
                ui.ctx().request_repaint();
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(2));
            }
            if copied {
                ui.colored_label(success_color(ui), "Report copied");
            }
        });
    }

    fn manual_pairing_ui(&mut self, ui: &mut Ui) {
        ui.weak("Leave both fields blank for automatic pairing. Only enter a cable interface or address if automatic pairing fails.");
        if self.session.is_some() {
            ui.weak("Disconnect to change these settings.");
        }
        ui.add_enabled_ui(self.session.is_none() && !self.checking_peer, |ui| {
            let label = ui.label("Cable interface");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.interface_text)
                        .hint_text("Automatic")
                        .margin(egui::Margin::symmetric(10, 7))
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(label.id)
                .changed()
            {
                self.peer_check = None;
            }
            if let Some(report) = &self.connection {
                for interface in &report.interfaces {
                    ui.horizontal_wrapped(|ui| {
                        if ui.button(&interface.name).clicked() {
                            self.interface_text.clone_from(&interface.name);
                            self.peer_check = None;
                        }
                        ui.weak(if interface.address.is_empty() {
                            &interface.status
                        } else {
                            &interface.address
                        });
                    });
                }
            }
            let label = ui.label("Other computer’s cable IP address");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.peer_text)
                        .margin(egui::Margin::symmetric(10, 7))
                        .desired_width(f32::INFINITY)
                        .hint_text("Automatic discovery"),
                )
                .labelled_by(label.id)
                .changed()
            {
                self.peer_check = None;
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        nonempty(&self.peer_text).is_some(),
                        egui::Button::new("Test connection"),
                    )
                    .on_hover_text("Open the app on the other computer before testing.")
                    .clicked()
                {
                    self.check_peer(ui.ctx());
                }
                if (!self.peer_text.is_empty() || !self.interface_text.is_empty())
                    && quiet_button(ui, "Reset to automatic").clicked()
                {
                    self.peer_text.clear();
                    self.interface_text.clear();
                    self.peer_check = None;
                }
            });
        });
        if self.checking_peer {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Testing the cable connection…");
            });
        } else if let Some(result) = &self.peer_check {
            match result {
                Ok(()) => {
                    ui.colored_label(
                        success_color(ui),
                        "The other computer is reachable over the cable.",
                    );
                }
                Err(error) => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        "Couldn’t reach the other computer.",
                    );
                    ui.label("Open the app on the other computer and check its cable address.");
                    ui.weak(error);
                }
            }
        }
    }

    fn saved_transfers_ui(&mut self, ui: &mut Ui, height: f32) {
        if self.destination.is_none() {
            ui.weak("Choose the folder where an interrupted transfer was being saved.");
            return;
        }
        if self.loading_pending || self.discarding {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking saved transfers…");
            });
        } else if self.saved.is_empty() {
            ui.weak("This folder has no interrupted transfers.");
        } else {
            ui.weak("To resume, have the other computer resend the same files and accept them into this folder.");
        }
        let can_discard = self.incoming.is_none()
            && !self.receiving
            && !self.discarding
            && !self.loading_pending
            && !self.picker.is_open();
        let row_height = ui.spacing().interact_size.y;
        let list_height =
            (ui.available_height() - row_height - ui.spacing().item_spacing.y).clamp(0.0, height);
        detail_scroll("saved-batches", list_height).show_rows(
            ui,
            row_height,
            self.saved.len(),
            |ui, rows| {
                for index in rows {
                    let item = &self.saved[index];
                    ui.push_id(&item.id, |ui| {
                        ui.allocate_ui_with_layout(
                            vec2(ui.available_width(), row_height),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                ui.add_space(12.0);
                                if ui
                                    .add_enabled(can_discard, egui::Button::new("Discard…"))
                                    .clicked()
                                {
                                    self.confirm_discard = Some(item.id.clone());
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    let short_id = item.id.get(..8).unwrap_or(&item.id);
                                    ui.strong(format!("Transfer {short_id}"))
                                        .on_hover_text(&item.id);
                                    let saved = if item.partial_bytes > 0 {
                                        format!(
                                            "{} saved · {} partial",
                                            size(item.bytes),
                                            size(item.partial_bytes)
                                        )
                                    } else {
                                        format!("{} saved", size(item.bytes))
                                    };
                                    ui.add(
                                        egui::Label::new(RichText::new(&saved).weak()).truncate(),
                                    )
                                    .on_hover_text(saved);
                                });
                            },
                        );
                    });
                }
            },
        );
        let mut discard = None;
        ui.horizontal_wrapped(|ui| {
            if let Some(id) = &self.confirm_discard {
                let short_id = id.get(..8).unwrap_or(id);
                ui.label(format!("Discard {short_id}?"));
                let keep = ui.button("Keep").clicked();
                if ui
                    .add_enabled(can_discard, egui::Button::new("Discard progress"))
                    .clicked()
                {
                    discard = Some(id.clone());
                }
                if keep {
                    self.confirm_discard = None;
                }
            } else if ui
                .add_enabled(
                    !self.loading_pending && !self.discarding,
                    egui::Button::new("Refresh"),
                )
                .clicked()
            {
                self.refresh_pending(ui.ctx());
            }
        });
        if let Some(id) = discard {
            self.confirm_discard = None;
            self.discard(ui.ctx(), id);
        }
    }
}

fn detail_scroll(id: impl std::hash::Hash, height: f32) -> egui::ScrollArea {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .max_height(height)
        .auto_shrink([false, false])
}

fn diagnostic_lines(ui: &mut Ui, scroll: egui::ScrollArea, lines: &[String]) {
    let row_height = ui.text_style_height(&TextStyle::Body);
    scroll.show_rows(ui, row_height, lines.len(), |ui, rows| {
        for line in &lines[rows] {
            detail_line(ui, line);
        }
    });
}

fn detail_line(ui: &mut Ui, line: &str) {
    ui.add(egui::Label::new(line).truncate().selectable(true))
        .on_hover_text(line);
}

fn column(ui: &mut Ui, body: impl FnOnce(&mut Ui)) {
    let width = ui.available_width().min(CONTENT_WIDTH);
    ui.with_layout(Layout::top_down(Align::Center), |ui| {
        ui.allocate_ui_with_layout(vec2(width, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(width);
            body(ui);
        });
    });
}

fn heading(ui: &mut Ui, title: &str) {
    ui.heading(RichText::new(title).strong());
}

fn primary_button(ui: &mut Ui, label: &str, enabled: bool) -> egui::Response {
    primary_button_with_width(ui, label, enabled, 80.0)
}

fn primary_button_with_width(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    width: f32,
) -> egui::Response {
    ui.scope(|ui| {
        if enabled {
            primary_style(ui);
        }
        ui.with_layout(ui.layout().with_main_align(Align::Center), |ui| {
            ui.add_enabled(
                enabled,
                egui::Button::new(RichText::new(label).strong()).min_size(vec2(width, 36.0)),
            )
        })
        .inner
    })
    .inner
}

fn centered_padding(available: f32, content: f32) -> f32 {
    ((available - content) * 0.5).max(16.0)
}

fn centered_caption(ui: &Ui, text: &str, color: Color32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple(
        text.to_owned(),
        TextStyle::Body.resolve(ui.style()),
        color,
        ui.available_width(),
    );
    job.halign = Align::Center;
    ui.fonts_mut(|fonts| fonts.layout_job(job))
}

fn quiet_button(ui: &mut Ui, label: &str) -> egui::Response {
    let text = RichText::new(label).text_style(TextStyle::Body);
    ui.add(egui::Button::new(text).frame_when_inactive(false))
}

fn settings_group(ui: &mut Ui, label: &str, rows: impl FnOnce(&mut Ui)) {
    ui.label(emphasis(label).size(14.).weak());
    surface(ui, false).inner_margin(4).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 2.;
        rows(ui);
    });
}

fn action_row(
    ui: &mut Ui,
    glyph: Icon,
    label: &str,
    value: Option<&str>,
    enabled: bool,
) -> egui::Response {
    let id = ui.id().with(label);
    let arrow = id.with("arrow");
    let leading = egui::Atom::custom(id, vec2(18., 18.));
    let trailing = egui::Atom::custom(arrow, vec2(14., 14.));
    let row = if let Some(value) = value {
        let value = RichText::new(value)
            .text_style(TextStyle::Body)
            .weak()
            .atom_shrink(true);
        egui::Button::new((leading, label, egui::Atom::grow(), value, trailing))
    } else {
        egui::Button::new((leading, label)).right_text(trailing)
    };
    let button = ui
        .add_enabled_ui(enabled, |ui| {
            row.frame_when_inactive(false)
                .truncate()
                .min_size(vec2(ui.available_width(), 40.))
                .atom_ui(ui)
        })
        .inner;
    let muted = ui.visuals().weak_text_color();
    if let Some(rect) = button.rect(id) {
        draw_icon(ui, glyph, rect, muted);
    }
    if let Some(rect) = button.rect(arrow) {
        draw_icon(ui, Icon::Next, rect, muted);
    }
    button.response
}

fn dialog_backdrop(ctx: &egui::Context) -> Color32 {
    Color32::from_black_alpha(if ctx.style().visuals.dark_mode {
        128
    } else {
        55
    })
}

fn surface(ui: &Ui, dragging: bool) -> Frame {
    let (fill, outline) = if dragging {
        (ui.visuals().faint_bg_color, ui.visuals().hyperlink_color)
    } else {
        (
            ui.visuals().window_fill,
            ui.visuals().widgets.noninteractive.bg_stroke.color,
        )
    };
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, outline))
        .corner_radius(12)
}

/// Keep both the identifiable beginning and the extension of a long name.
fn file_label(ui: &mut Ui, name: &str, style: TextStyle) -> egui::Response {
    let font = style.resolve(ui.style());
    let width = ui.available_width() - 2.;
    let text = ui.fonts_mut(|fonts| {
        let mut measured = 0.;
        for c in name.chars() {
            measured += fonts.glyph_width(&font, c);
            if measured > width {
                break;
            }
        }
        if measured <= width {
            return name.to_owned();
        }
        let space = width - fonts.glyph_width(&font, '…');
        let mut used = 0.;
        let mut tail = name.len();
        for (index, c) in name.char_indices().rev() {
            let next = used + fonts.glyph_width(&font, c);
            if next > space * 0.36 {
                break;
            }
            used = next;
            tail = index;
        }
        let mut head = 0;
        for (index, c) in name[..tail].char_indices() {
            used += fonts.glyph_width(&font, c);
            if used > space {
                break;
            }
            head = index + c.len_utf8();
        }
        format!("{}…{}", &name[..head], &name[tail..])
    });
    let text = if style == TextStyle::Small {
        RichText::new(text).small().weak()
    } else {
        RichText::new(text)
    };
    ui.add(egui::Label::new(text).truncate())
}

fn item_list(
    ui: &mut Ui,
    id: &str,
    count: usize,
    height: f32,
    dragging: bool,
    mut row: impl FnMut(&mut Ui, usize),
) {
    surface(ui, dragging)
        .inner_margin(egui::Margin::symmetric(12, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.;
            ui.spacing_mut().scroll.floating_allocated_width = 6.;
            let height = (height - 10.).max(ROW);
            egui::ScrollArea::vertical()
                .id_salt(id)
                .auto_shrink([false, false])
                .max_height(height)
                .min_scrolled_height(height)
                .show_rows(ui, ROW, count, |ui, range| {
                    for index in range {
                        ui.push_id(index, |ui| {
                            let top = ui.cursor().top();
                            if index > 0 {
                                let start = ui.cursor().left() + 42.;
                                let end = ui.max_rect().right();
                                ui.painter().hline(
                                    start..=end,
                                    top,
                                    ui.visuals().widgets.noninteractive.bg_stroke,
                                );
                            }
                            ui.allocate_ui_with_layout(
                                vec2(ui.available_width(), ROW),
                                Layout::top_down(Align::Min),
                                |ui| row(ui, index),
                            );
                        });
                    }
                });
        });
}

fn item_count(count: usize) -> String {
    if count == 1 {
        "1 item".into()
    } else {
        format!("{count} items")
    }
}
