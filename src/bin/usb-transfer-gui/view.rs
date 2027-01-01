use super::appearance::{
    Icon, draw_icon, emphasis, field_label, file_icon, icon, icon_button, icon_only, primary_style,
    success_color, toolbar_color,
};
use super::{
    Desktop, ItemSize, OTHER_COMPUTER, Page, Pairing, Pick, SourceKind, TransferResult,
    display_name, nonempty, size,
};
use eframe::egui::{
    self, Align, AtomExt as _, Color32, Frame, Layout, RichText, TextStyle, Ui, vec2,
};
use std::time::Duration;
use usb_direct_transfer::{CheckState, ConnectionReport, LinkStatus, SessionError};

const ROW: f32 = 26.;
const ACTION_HEIGHT: f32 = 32.;
pub(super) const SOURCES: egui::KeyboardShortcut =
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::O);
pub(super) const FOLDERS: egui::KeyboardShortcut = egui::KeyboardShortcut::new(
    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
    egui::Key::O,
);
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
            Self::TransferResult => "Transfer details",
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
        let small = ctx.content_rect().height() < 180.;
        let margin = if ctx.content_rect().width() < 500. {
            8
        } else {
            12
        };
        if !comparing && self.detail.is_none() && !self.picker.is_open() {
            let open_settings =
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Comma));
            if open_settings {
                self.page = Page::Settings;
            } else if self.page == Page::Settings
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.close_settings();
            } else if self.page == Page::Transfers && self.incoming.is_none() {
                if self.queue.open
                    && !egui::Popup::is_any_open(ctx)
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    self.queue.open = false;
                }
                // Test the more specific shortcut first. egui accepts extra Shift.
                if ctx.input_mut(|i| i.consume_shortcut(&FOLDERS)) {
                    self.open_picker(frame, Pick::Folders);
                } else if ctx.input_mut(|i| i.consume_shortcut(&SOURCES)) {
                    self.open_picker(frame, Pick::Sources);
                }
            }
        }

        let dragging = self.page == Page::Transfers
            && !comparing
            && self.incoming.is_none()
            && ctx.input(|input| !input.raw.hovered_files.is_empty());
        let panel = Frame::central_panel(&ctx.style()).inner_margin(0);
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            if !comparing {
                Frame::new()
                    .fill(toolbar_color(ui))
                    .inner_margin(egui::Margin::symmetric(
                        margin - 4,
                        if small { 1 } else { 4 },
                    ))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        self.toolbar_ui(ui, frame);
                    });
            }
            let vertical = if small {
                3
            } else if self.busy() && !self.queue.open {
                5
            } else {
                8
            };
            let mut body = Frame::new().inner_margin(egui::Margin::symmetric(margin, vertical));
            if dragging {
                body = body.fill(ui.visuals().faint_bg_color);
            }
            body.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = if small { 2. } else { 5. };
                let height = ui.available_height();
                egui::ScrollArea::vertical()
                    .id_salt((
                        self.page,
                        comparing,
                        self.incoming.is_some(),
                        self.busy(),
                        self.queue.open,
                    ))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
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
                        } else if self.busy() && !self.queue.open {
                            self.active_transfer_ui(ui, bottom - ui.cursor().top());
                        } else {
                            self.send_ui(ui, frame, bottom, dragging);
                        }
                    });
            });
        });
        self.detail_ui(ctx);
        self.restore_transfer_height(ctx);
    }

    fn close_settings(&mut self) {
        self.page = Page::Transfers;
        self.confirm_discard = None;
    }

    fn toolbar_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        if self.page == Page::Settings {
            egui::Sides::new().height(30.).show(
                ui,
                |ui| {
                    let back = match (ui.available_width() < 368., self.incoming.is_some()) {
                        (true, true) => "Back (1)",
                        (false, true) => "Transfers (1)",
                        (_, false) => "Transfers",
                    };
                    if icon_button(ui, Icon::Back, back, vec2(0., 30.), false)
                        .on_hover_text("Back to transfers (Esc)")
                        .clicked()
                    {
                        self.close_settings();
                    }
                    ui.separator();
                    ui.label(emphasis("Settings"));
                },
                |ui| {
                    let dark = ui.visuals().dark_mode;
                    let (glyph, label, theme) = if dark {
                        (Icon::Sun, "Light theme", egui::Theme::Light)
                    } else {
                        (Icon::Moon, "Dark theme", egui::Theme::Dark)
                    };
                    if icon_only(ui, glyph, label, 30.).clicked() {
                        ui.ctx().set_theme(theme);
                    }
                },
            );
            return;
        }
        if let Pairing::Searching(started) = self.pairing
            && let Some(delay) = PAIRING_HINT_DELAY.checked_sub(started.elapsed())
        {
            ui.ctx().request_repaint_after(delay);
        }
        let narrow = ui.available_width() < 395.;
        let compact = ui.available_width() < 485.;
        let active = match self.active_transport {
            Some(super::Transport::Thunderbolt) if compact => "Thunderbolt",
            Some(kind) => kind.label(),
            None => "Cable",
        };
        let open_peer = "Open the app on both computers.";
        let detected = self.detected_link();
        let blocked = self
            .connection
            .as_ref()
            .is_some_and(|report| report.usb_block.is_some() && report.preferred().is_none());
        let (title, hint, action) = match &self.pairing {
            Pairing::Idle if blocked => (
                "USB blocked".into(),
                "Unplug if safe. Check both ports.",
                Some("Cable help"),
            ),
            Pairing::Idle if !self.options().automatic() => (
                "Manual pairing".into(),
                "Ready to connect.",
                Some("Connect"),
            ),
            Pairing::Idle if let Some(kind) = detected => (
                format!("{} detected", kind.label()),
                open_peer,
                Some("Connect"),
            ),
            Pairing::Idle if self.connection.is_none() => ("Checking the cable…".into(), "", None),
            Pairing::Idle => (
                format!("Waiting for {OTHER_COMPUTER}"),
                "Use an intact USB-C to USB-C data cable.",
                Some("Cable help"),
            ),
            Pairing::Preparing(LinkStatus::Authorizing) => (
                "Allow USB access".into(),
                "Approve the usb-ncm request in Ubuntu.",
                Some("Cancel"),
            ),
            Pairing::Preparing(LinkStatus::Waiting) => (
                "Waiting for a cable".into(),
                "Use an intact USB-C to USB-C data cable.",
                Some("Cancel"),
            ),
            Pairing::Preparing(state) => (
                state.to_string(),
                "Keep your Mac awake and unlocked.",
                Some("Cancel"),
            ),
            Pairing::PortBusy => (
                "Pairing port in use".into(),
                "Close any other copies of the app.",
                Some("Cancel"),
            ),
            Pairing::Searching(started) if started.elapsed() >= PAIRING_HINT_DELAY => (
                format!("Waiting for {OTHER_COMPUTER}"),
                open_peer,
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
                self.peer_label().to_owned(),
                active,
                (!self.busy() && self.incoming.is_none()).then_some("Disconnect"),
            ),
            Pairing::Disconnecting => ("Disconnecting…".into(), "", None),
            Pairing::Compare(_) => return,
        };
        let status = match self.pairing {
            Pairing::Paired => success_color(ui),
            Pairing::Idle if blocked => ui.visuals().error_fg_color,
            Pairing::Idle if detected.is_none() => ui.visuals().weak_text_color(),
            _ => ui.visuals().hyperlink_color,
        };
        let hint = match self.pairing {
            Pairing::Paired if self.busy() && compact => String::new(),
            Pairing::Paired if !self.busy() && !compact => format!("{hint} · Encrypted"),
            _ => hint.into(),
        };
        let connected = matches!(self.pairing, Pairing::Paired);
        let ((), (settings, clicked)) = egui::Sides::new().height(30.).shrink_left().show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 7.;
                ui.add_space(4.);
                connection_status(ui, status, title, hint, connected);
            },
            |ui| {
                ui.spacing_mut().button_padding.x = if compact { 6. } else { 10. };
                let settings = icon_only(ui, Icon::Settings, "Settings", 30.).clicked();
                if self.busy() && self.incoming.is_none() && matches!(self.pairing, Pairing::Paired)
                {
                    if self.queue.open {
                        if icon_button(ui, Icon::Back, "Back to transfer", vec2(0., 30.), false)
                            .on_hover_text("Show transfer progress (Esc)")
                            .clicked()
                        {
                            self.queue.open = false;
                        }
                    } else {
                        if !self.queue.waiting.is_empty() || !self.queued.is_empty() {
                            self.queue_button(ui, narrow);
                        }
                        self.add_items_button(ui, frame, false);
                    }
                }
                let clicked = action.is_some_and(|label| {
                    let glyph = match label {
                        "Connect" => Icon::Cable,
                        "Cable help" => Icon::Shield,
                        "Disconnect" => Icon::Unplug,
                        _ => Icon::Close,
                    };
                    icon_button(ui, glyph, label, vec2(0., 28.), false).clicked()
                });
                (settings, clicked)
            },
        );
        if settings {
            self.page = Page::Settings;
        } else if clicked && action == Some("Cable help") {
            self.diagnostics_tab = DiagnosticsTab::Overview;
            self.detail = Some(Detail::Connection);
        } else if clicked {
            if matches!(self.pairing, Pairing::Idle) {
                self.begin();
            } else {
                self.request_disconnect();
            }
        }
    }

    fn queue_button(&mut self, ui: &mut Ui, narrow: bool) {
        let count = self.queue.waiting.len();
        let label = if count == 0 {
            "Queue".into()
        } else {
            format!("Queue ({count})")
        };
        let paused = count > 0 && !self.queue.running;
        let glyph = if paused { Icon::Pause } else { Icon::Queue };
        let queue = if narrow {
            icon_only(ui, glyph, &label, 30.)
        } else {
            icon_button(ui, glyph, &label, vec2(0., 30.), false)
        };
        let hint = if paused {
            "Queue paused. View, edit or resume upcoming transfers."
        } else {
            "View and edit upcoming transfers"
        };
        if queue.on_hover_text(hint).clicked() {
            self.queue.open = true;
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
                    "Confirm on both computers only if the codes match.",
                    ui.visuals().text_color(),
                );
                ui.add_space(centered_padding(
                    height,
                    158.0 + caption.size().y - ui.text_style_height(&TextStyle::Body),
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
                ui.add_space(3.0);
                ui.add(
                    egui::Label::new(RichText::new(code).monospace().size(24.0)).selectable(true),
                );
                ui.add_space(3.0);
                if let Some(remember) = &mut self.remember_choice {
                    let label = if self.replacing {
                        "Replace the previously remembered computer"
                    } else {
                        "Remember this computer and reconnect automatically"
                    };
                    ui.scope(|ui| {
                        let widgets = &mut ui.visuals_mut().widgets;
                        widgets.inactive.corner_radius = 3.into();
                        widgets.hovered.corner_radius = 3.into();
                        widgets.active.corner_radius = 3.into();
                        ui.checkbox(remember, label);
                    });
                } else {
                    ui.weak("This pairing applies only to the current session.");
                }
                ui.add_space(3.0);
                let button_width = 122.0;
                let row_width = 2.0 * button_width + ui.spacing().item_spacing.x;
                ui.allocate_ui_with_layout(
                    vec2(row_width, 30.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        (
                            ui.scope(|ui| {
                                primary_style(ui);
                                ui.add(
                                    egui::Button::new("Codes match")
                                        .min_size(vec2(button_width, 30.)),
                                )
                                .clicked()
                            })
                            .inner,
                            ui.add(
                                egui::Button::new("Codes differ")
                                    .frame_when_inactive(false)
                                    .min_size(vec2(button_width, 30.0)),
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

    fn send_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame, bottom: f32, dragging: bool) {
        // A receipt from earlier in the queue shouldn't read like a success
        // for the batch that just failed. Keep it available after dismissal.
        if !self.busy() && self.error.is_none() {
            self.transfer_result_banner(ui);
        }
        let empty = self.queued.is_empty() && self.queue.waiting.is_empty();
        let gap = ui.spacing().item_spacing.y;
        let height = bottom - ui.cursor().top() - ACTION_HEIGHT - 2. * gap - 1.;
        if empty && !self.busy() {
            self.start_ui(ui, frame, height, dragging);
            return;
        }
        if empty {
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), height.max(ROW)),
                Layout::top_down(Align::Center),
                |ui| {
                    ui.set_min_height(height.max(ROW));
                    let content = 22. + 2. * (ui.text_style_height(&TextStyle::Body) + gap);
                    ui.add_space(centered_padding(height, content));
                    icon(ui, Icon::Queue, 22., ui.visuals().hyperlink_color);
                    ui.label(emphasis(if dragging {
                        "Release to add items"
                    } else {
                        "Drop files and folders here"
                    }));
                    ui.weak("Review them, then choose Add to queue.");
                },
            );
        } else {
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 1.;
                self.review_ui(ui, height, dragging);
            });
        }
        ui.add(egui::Separator::default().spacing(1.));
        // A transfer can finish between a press and a release. Keep the new
        // Send button from inheriting a press meant for Add to queue.
        let actions = (
            self.busy(),
            self.queue.waiting.is_empty(),
            self.queued.is_empty(),
        );
        ui.push_id(actions, |ui| self.send_actions(ui, frame));
    }

    fn start_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame, height: f32, dragging: bool) {
        let first_connection = !self.remembered
            && self.store.is_some()
            && self.options().automatic()
            && matches!(
                self.pairing,
                Pairing::Idle | Pairing::Preparing(_) | Pairing::Searching(_)
            );
        let gap = ui.spacing().item_spacing.y;
        let notice = "The first computer you connect will be remembered.";
        let stack = first_connection && ui.available_width() < 560.;
        let notice_height = if stack {
            ui.text_style_height(&TextStyle::Small) + gap
        } else {
            0.
        };
        let folder_height = if stack { ROW } else { ACTION_HEIGHT };
        // Allow for pixel rounding when the notice wraps onto its own row at high zoom.
        let available =
            (height + ACTION_HEIGHT - folder_height - notice_height - 2.).max(ACTION_HEIGHT);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), available),
            Layout::top_down(Align::Center),
            |ui| {
                ui.set_min_height(available);
                let content = ACTION_HEIGHT + gap + ui.text_style_height(&TextStyle::Body);
                let show_hint = available >= content;
                ui.add_space(centered_padding(
                    available,
                    if show_hint { content } else { ACTION_HEIGHT },
                ));
                self.add_items_button(ui, frame, true);
                if show_hint {
                    ui.weak(if dragging {
                        "Release to add items"
                    } else {
                        "or drop files and folders here"
                    });
                }
            },
        );
        ui.add(egui::Separator::default().spacing(1.));
        egui::Sides::new().height(folder_height).shrink_left().show(
            ui,
            |ui| {
                ui.spacing_mut().button_padding.x = 0.;
                self.save_folder_ui(ui, frame);
            },
            |ui| {
                if first_connection && !stack {
                    ui.label(RichText::new(notice).weak().small());
                }
            },
        );
        if stack {
            ui.label(RichText::new(notice).weak().small());
        }
    }

    fn send_actions(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        let count = self.unsent_count();
        let empty = count == 0;
        let waiting = self.queue.waiting.len();
        let selected = !self.queued.is_empty();
        let busy = self.busy();
        let ready = matches!(self.pairing, Pairing::Paired) && !self.picker.is_open();
        let width = ui.available_width();
        let compact = width < 490.;
        let narrow = width < 410.;
        egui::Sides::new().height(ACTION_HEIGHT).shrink_right().show(ui, |ui| {
            if compact {
                ui.spacing_mut().button_padding.x = if narrow { 4. } else { 6. };
                ui.spacing_mut().item_spacing.x = 4.;
            }
            self.add_items_button(ui, frame, empty);
            if !empty && !busy {
                let label = match (waiting, selected) {
                    (0, _) => format!("Send to {}", self.peer_label()),
                    (_, true) => "Send all".into(),
                    _ => "Start queue".into(),
                };
                let send = ui.add_enabled_ui(ready, |ui| {
                    if ready { primary_style(ui); }
                    if waiting == 0 {
                        // Keep the button stable when Clear all appears on a second item.
                        let queue = if narrow { 60. } else if compact { 110. } else { 144. };
                        let clear = if width < 565. { ACTION_HEIGHT } else { 100. };
                        ui.set_max_width(ui.available_width() - queue - clear - ui.spacing().item_spacing.x);
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                    }
                    if narrow {
                        ui.add(egui::Button::new(&label).min_size(vec2(0., ACTION_HEIGHT)))
                    } else {
                        icon_button(ui, Icon::Send, &label,
                            vec2(if compact { 0. } else { 138. }, ACTION_HEIGHT), true)
                    }
                }).inner.on_disabled_hover_text("Connect both computers before sending.");
                let hint = if waiting == 0 {
                    label.as_str()
                } else {
                    "Send the queued transfers in order, then the current selection."
                };
                if send.on_hover_text(hint).clicked() {
                    self.send_selection();
                }
            }
            if selected {
                let label = if narrow && !busy { "Queue" } else { "Add to queue" };
                let queue = ui.add_enabled_ui(!self.picker.is_open(), |ui| {
                    if busy || !ready { primary_style(ui); }
                    if compact {
                        ui.add(egui::Button::new(label).min_size(vec2(0., ACTION_HEIGHT)))
                    } else {
                        icon_button(ui, Icon::Enqueue, label, vec2(0., ACTION_HEIGHT), true)
                    }
                }).inner;
                let hint = if busy && (self.queue.running || waiting == 0) {
                    "Send this selection after the current and queued transfers finish."
                } else {
                    "Keep this selection together as a separate transfer."
                };
                if queue.on_hover_text(hint).clicked() {
                    self.enqueue_selection();
                    if busy && self.queue.running {
                        self.queue.open = false;
                    }
                }
            }
            if busy && waiting > 0 {
                let label = match (self.queue.running, compact && selected) {
                    (true, true) => "Pause",
                    (false, true) => "Resume",
                    (true, false) => "Pause queue",
                    (false, false) => "Resume queue",
                };
                let toggle = if self.queue.running { Icon::Pause } else { Icon::Play };
                if ui.add_enabled_ui(ready, |ui| {
                    if compact && selected {
                        ui.add(egui::Button::new(label).min_size(vec2(0., ACTION_HEIGHT)))
                    } else {
                        icon_button(ui, toggle, label, vec2(0., ACTION_HEIGHT), true)
                    }
                }).inner
                    .on_hover_text("Let the current transfer finish and control whether the next one starts.").clicked()
                {
                    self.queue.running = !self.queue.running;
                }
            }
            if count > 1 || waiting > 0 {
                let clear = if width < 565. {
                    icon_only(ui, Icon::Trash, "Clear all", ACTION_HEIGHT)
                } else {
                    icon_button(ui, Icon::Trash, "Clear all", vec2(0., ACTION_HEIGHT), false)
                };
                if clear.on_hover_text("Remove all waiting and selected items.").clicked() {
                    self.queued.clear();
                    self.queue.waiting.clear();
                }
            }
        }, |ui| {
            if empty && busy {
                ui.weak("Queue is empty");
            } else if waiting > 0 && ui.available_width() > 95. {
                ui.weak(format!("{waiting} queued"));
            }
        });
    }

    fn add_items_button(&mut self, ui: &mut Ui, frame: &eframe::Frame, primary: bool) {
        let toolbar = self.busy() && !self.queue.open;
        let button = ui
            .add_enabled_ui(!self.picker.is_open(), |ui| {
                if toolbar && ui.ctx().content_rect().width() < 430. {
                    return icon_only(ui, Icon::Plus, "Add items", 30.);
                }
                if primary {
                    primary_style(ui);
                }
                let width = if ui.available_width() < 465. {
                    0.
                } else {
                    116.
                };
                let height = if toolbar { 30. } else { ACTION_HEIGHT };
                icon_button(ui, Icon::Plus, "Add items", vec2(width, height), !toolbar)
            })
            .inner;
        if cfg!(target_os = "macos") {
            if button
                .on_hover_text(ui.ctx().format_shortcut(&SOURCES))
                .clicked()
            {
                self.open_picker(frame, Pick::Sources);
            }
        } else if button.enabled() {
            // A portal request can select files or directories, but cannot mix them.
            egui::Popup::menu(&button)
                .align(egui::RectAlign::TOP_START)
                .gap(4.)
                .show(|ui| {
                    ui.set_min_width(194.);
                    ui.spacing_mut().item_spacing.y = 2.;
                    ui.spacing_mut().button_padding.x = 10.;
                    for (kind, label, shortcut) in [
                        (Pick::Sources, "Files", SOURCES),
                        (Pick::Folders, "Folders", FOLDERS),
                    ] {
                        let choice = egui::Button::new(label).shortcut_text(
                            RichText::new(ui.ctx().format_shortcut(&shortcut)).small(),
                        );
                        if ui.add(choice).clicked() {
                            ui.close();
                            self.open_picker(frame, kind);
                        }
                    }
                });
        }
    }

    fn review_ui(&mut self, ui: &mut Ui, height: f32, dragging: bool) {
        let mut remove = None;
        let mut reorder = None;
        let waiting = self.queue.waiting.len();
        let count = self.unsent_count();
        if waiting == 0 && count == 1 && height >= 66. && !dragging {
            self.queue.reveal = None;
            let (path, item) = self.queued.first().unwrap();
            let width = ui.available_width();
            let row = ((height - 3.) / 2.).min(48.);
            let label_width = if width < 500. { 58. } else { 94. };
            let removed = ui
                .allocate_ui_with_layout(
                    vec2(width, row),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        field_label(ui, "From", label_width);
                        ui.allocate_ui_with_layout(
                            vec2(ui.available_width(), ROW),
                            Layout::top_down(Align::Min),
                            |ui| selection_row(ui, path, item),
                        )
                        .inner
                    },
                )
                .inner;
            ui.add(egui::Separator::default().spacing(1.));
            ui.allocate_ui_with_layout(
                vec2(width, row),
                Layout::left_to_right(Align::Center),
                |ui| {
                    field_label(ui, "To", label_width);
                    icon(ui, Icon::FolderIn, 18., ui.visuals().hyperlink_color);
                    ui.add(egui::Label::new(self.peer_label()).truncate())
                        .on_hover_text("The receiver chooses the save folder on approval.");
                    let hint = ui.painter().layout_no_wrap(
                        "Save folder chosen on approval".into(),
                        TextStyle::Small.resolve(ui.style()),
                        ui.visuals().weak_text_color(),
                    );
                    if hint.size().x <= ui.available_width() {
                        ui.label(hint);
                    }
                },
            );
            if removed {
                self.remove_unsent(0, 0);
            }
            return;
        }
        let total = self
            .queue
            .waiting
            .iter()
            .chain([&self.queued])
            .flat_map(|batch| batch.values())
            .try_fold(0u64, |sum, item| {
                let size = item
                    .preview
                    .size
                    .get()
                    .ok_or("Calculating…")?
                    .ok_or("Size unavailable")?;
                sum.checked_add(size.bytes()).ok_or("Size unavailable")
            });
        let total = total.map(size).unwrap_or_else(str::to_owned);
        let bottom = ui.cursor().top() + height;
        let compact = ui.available_width() < 405.;
        egui::Sides::new().height(18.).shrink_left().show(
            ui,
            |ui| {
                if dragging {
                    ui.label(emphasis("Release to add items"));
                } else if compact {
                    ui.add(
                        egui::Label::new(emphasis(format!("To {}", self.peer_label()))).truncate(),
                    );
                } else {
                    ui.label(emphasis("This computer"));
                    icon(ui, Icon::Right, 16., ui.visuals().weak_text_color());
                    ui.add(egui::Label::new(emphasis(self.peer_label())).truncate())
                        .on_hover_text("The receiver chooses the save folder on approval.");
                }
            },
            |ui| {
                ui.weak(format!("{}  ·  {total}", item_count(count)));
            },
        );
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("files-to-send")
            .stick_to_bottom(waiting > 0 && !self.queued.is_empty());
        let list_height = bottom - ui.cursor().top();
        if let Some(row) = self.queue.reveal.take() {
            let max_offset = (count as f32 * ROW - list_height.max(ROW)).max(0.);
            scroll = scroll.vertical_scroll_offset((row as f32 * ROW).min(max_offset));
        }
        item_list(ui, scroll, count, list_height, |ui, row| {
            let (position, index, batch) = self.unsent_row(row);
            let (path, item) = batch.get_index(index).unwrap();
            // Rows move as the queue advances. The preview belongs to
            // this particular selection, even if two batches use the same path.
            let clicked = ui
                .push_id(std::sync::Arc::as_ptr(&item.preview), |ui| {
                    let draw_item = |ui: &mut Ui| selection_row(ui, path, item);
                    if waiting == 0 {
                        return draw_item(ui);
                    }
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), ROW),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            if let Some(to) = queue_position(ui, position, waiting, index == 0) {
                                reorder = Some((position, to));
                            }
                            ui.allocate_ui_with_layout(
                                vec2(ui.available_width(), ROW),
                                Layout::top_down(Align::Min),
                                draw_item,
                            )
                            .inner
                        },
                    )
                    .inner
                })
                .inner;
            if clicked {
                remove = Some((position, index));
            }
        });
        if let Some((position, index)) = remove {
            self.remove_unsent(position, index);
        } else if let Some((from, to)) = reorder {
            self.queue.waiting.swap(from, to);
        }
    }

    fn save_folder_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        let can_choose = !self.picker.is_open() && !self.receiving && !self.discarding;
        let name = self
            .destination
            .as_deref()
            .map(usb_direct_transfer::display_path);
        let (label, value) = match (ui.layout().main_dir(), name.as_deref()) {
            (egui::Direction::LeftToRight, None) => ("Choose save folder…", None),
            (egui::Direction::LeftToRight, value) => ("Save to", value),
            (_, value) => ("Save folder", Some(value.unwrap_or("Choose folder"))),
        };
        let shortened = value.map(|path| {
            let caption = ui.painter().layout_no_wrap(
                label.to_owned(),
                TextStyle::Button.resolve(ui.style()),
                ui.visuals().text_color(),
            );
            // Leave room for the caption, both icons and the button padding.
            let width = ui.available_width()
                - caption.size().x
                - 18.
                - 14.
                - 4. * ui.spacing().icon_spacing
                - 2. * ui.spacing().button_padding.x;
            elided_name(ui, path, width)
        });
        let button = action_row(ui, Icon::FolderIn, label, shortened.as_deref(), can_choose);
        if let Some(path) = value {
            button.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    button.enabled(),
                    format!("{label} {path}"),
                )
            });
        }
        if button
            .on_hover_ui(|ui| {
                ui.label("Choose where to save incoming files");
                if let Some(path) = &name {
                    ui.weak(path);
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
            item_count(incoming.items.len()),
            size(incoming.bytes)
        );
        // Reserve a separate row for the destination only in narrow windows.
        let stack = ui.available_width() < 500.;
        ui.spacing_mut().item_spacing.y = if stack { 3. } else { 5. };
        egui::Sides::new().height(18.).shrink_left().show(
            ui,
            |ui| section_title(ui, &format!("From {}", incoming.peer_name)),
            |ui| ui.weak(summary),
        );
        let gap = ui.spacing().item_spacing.y;
        let folder_height = if stack {
            ui.spacing().interact_size.y + gap
        } else {
            0.
        };
        let height = bottom - ui.cursor().top() - ACTION_HEIGHT - 2. * gap - 1. - folder_height;
        item_list(
            ui,
            egui::ScrollArea::vertical().id_salt("incoming-files"),
            incoming.items.len(),
            height,
            |ui, index| {
                let item = &incoming.items[index];
                transfer_item_row(ui, item);
            },
        );
        ui.add(egui::Separator::default().spacing(1.));
        let has_folder = self.destination.is_some();
        let receiving = self.receiving;
        let can_respond = !self.picker.is_open()
            && !receiving
            && !self.discarding
            && matches!(self.pairing, Pairing::Paired);
        let folder = |ui: &mut Ui| {
            ui.spacing_mut().button_padding.x = 0.;
            self.save_folder_ui(ui, frame);
        };
        let actions = |ui: &mut Ui| {
            let accept = ui
                .add_enabled_ui(can_respond && has_folder, |ui| {
                    if has_folder {
                        primary_style(ui);
                    }
                    icon_button(
                        ui,
                        Icon::Tray,
                        "Accept transfer",
                        vec2(144., ACTION_HEIGHT),
                        true,
                    )
                })
                .inner;
            let accepted = accept.clicked();
            if !has_folder {
                accept.on_disabled_hover_text("Choose a save folder first.");
            }
            let decline = ui
                .add_enabled_ui(can_respond, |ui| {
                    icon_button(ui, Icon::Decline, "Decline", vec2(90., ACTION_HEIGHT), true)
                })
                .inner;
            if receiving {
                ui.spinner();
            }
            (accepted, decline.clicked())
        };
        let (accept, decline) = if stack {
            ui.horizontal(folder);
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), ACTION_HEIGHT),
                Layout::right_to_left(Align::Center),
                actions,
            )
            .inner
        } else {
            egui::Sides::new()
                .height(ACTION_HEIGHT)
                .spacing(16.)
                .shrink_left()
                .show(ui, folder, actions)
                .1
        };
        if accept || decline {
            self.respond_to_transfer(accept);
        }
    }

    fn transfer_result_banner(&mut self, ui: &mut Ui) {
        let Some(result) = &self.result else {
            return;
        };
        let compact = ui.available_width() < 405.;
        let (title, received, summary) = match result {
            TransferResult::Canceled => ("Transfer canceled", false, None),
            TransferResult::Completed {
                saved_to, summary, ..
            } => {
                let title = match (saved_to.is_some(), compact) {
                    (true, true) => "Received",
                    (true, false) => "Transfer received",
                    (false, true) => "Sent",
                    (false, false) => "Transfer sent",
                };
                (title, saved_to.is_some(), Some(summary))
            }
        };
        let has_details = matches!(result, TransferResult::Completed { batches, .. } if !batches.is_empty())
            || summary.is_some_and(|summary| {
                !summary.renamed.is_empty()
                    || !summary.skipped.is_empty()
                    || summary.additional_renamed > 0
                    || summary.additional_skipped > 0
                    || summary.reused_bytes > 0
            });
        let (_, (dismiss, details, open_folder)) =
            egui::Sides::new().height(26.).shrink_left().wrap().show(
                ui,
                |ui| {
                    if summary.is_some() {
                        let color = success_color(ui);
                        icon(ui, Icon::Check, 18., color);
                        if let TransferResult::Completed {
                            saved_to: None,
                            batches,
                            ..
                        } = result
                            && batches.len() > 1
                        {
                            ui.colored_label(
                                color,
                                emphasis(format!("{} transfers sent", batches.len())),
                            );
                        } else {
                            ui.colored_label(color, emphasis(title));
                            if let TransferResult::Completed { batches, .. } = result
                                && let [batch] = batches.as_slice()
                                && ui.available_width() > 90.
                            {
                                let mut detail = size(batch.bytes);
                                if let Some(metrics) = &batch.metrics
                                    && ui.available_width() > 262.
                                {
                                    detail.push_str("  ·  ");
                                    detail.push_str(&metrics.summary());
                                }
                                ui.label(RichText::new(detail).weak().small());
                            }
                        }
                    } else {
                        ui.weak(title);
                    }
                },
                |ui| {
                    if compact {
                        ui.spacing_mut().item_spacing.x = 3.;
                        ui.spacing_mut().button_padding.x = 5.;
                    }
                    let dismiss = icon_only(ui, Icon::Close, "Dismiss", 26.).clicked();
                    let open = received
                        && icon_button(ui, Icon::OpenFolder, "Open folder", vec2(0., 26.), false)
                            .clicked();
                    let details = has_details
                        && quiet_button(ui, "Details")
                            .on_hover_text("Transfer details")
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
        let waiting = !self.queue.waiting.is_empty();
        let message = match error {
            SessionError::SelectionChanged(path) => {
                let prefix = if waiting { "Queue paused. " } else { "" };
                format!(
                    "{prefix}Remove and re-add “{}” because it changed.",
                    display_name(path)
                )
            }
            SessionError::Unreadable { path, .. } if waiting => {
                format!("Queue paused. Cannot read “{}”.", display_name(path))
            }
            SessionError::NoInterface => {
                "Reconnect the cable, then check Connection diagnostics in Settings.".into()
            }
            SessionError::Declined if waiting => "Transfer declined. The queue is paused.".into(),
            SessionError::Declined => "The other computer declined the transfer.".into(),
            SessionError::SenderPreparationFailed => {
                "The sender could not prepare the files.".into()
            }
            _ => error.to_string(),
        };
        let (_, dismiss) = egui::Sides::new().shrink_left().wrap().show(
            ui,
            |ui| {
                let color = ui.visuals().error_fg_color;
                if matches!(error, SessionError::SelectionChanged(_))
                    || (waiting && matches!(error, SessionError::Unreadable { .. }))
                {
                    // Keep the failed item and retry controls in reach even
                    // when the source is many directories deep.
                    ui.add(
                        egui::Label::new(RichText::new(message).color(color))
                            .truncate()
                            .show_tooltip_when_elided(false),
                    )
                    .on_hover_text(error.to_string())
                } else {
                    ui.colored_label(color, message)
                }
            },
            |ui| icon_only(ui, Icon::Close, "Dismiss error", 26.).clicked(),
        );
        if dismiss {
            self.error = None;
        }
    }

    fn settings_ui(&mut self, ui: &mut Ui, frame: &eframe::Frame) {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            ui.spacing_mut().button_padding.x = 5.;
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
            ui.separator();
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
        let width = (bounds.width() - 38.).min(606.);
        let max_height = (bounds.height() - 74.).clamp(64., 410.);
        let height = match detail {
            Detail::Remembered => max_height.min(120.),
            Detail::SavedTransfers if self.saved.is_empty() => max_height.min(66.),
            Detail::ManualPairing => max_height.min(280.0),
            Detail::TransferResult => max_height.min(235.0),
            _ => max_height,
        };
        let modal = egui::Modal::new(egui::Id::new(("detail", detail)))
            .backdrop_color(dialog_backdrop(ctx))
            .frame(Frame::popup(&ctx.style()).inner_margin(8.))
            .show(ctx, |ui| {
                ui.set_width(width);
                egui::Sides::new().shrink_left().wrap().show(
                    ui,
                    |ui| {
                        ui.label(emphasis(detail.title()).size(16.));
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
                        match detail {
                            Detail::Connection => self.connection_help_ui(ui, height),
                            Detail::ManualPairing => {
                                detail_scroll("manual", height)
                                    .show(ui, |ui| self.manual_pairing_ui(ui));
                            }
                            Detail::Remembered => {
                                detail_scroll("remembered", height).show(ui, |ui| {
                                if let Some(error) = &self.storage_error {
                                    ui.colored_label(ui.visuals().error_fg_color, error);
                                } else {
                                    ui.label(format!("{OTHER_COMPUTER} can reconnect over USB or Thunderbolt while both apps are open."));
                                    ui.label("Each incoming transfer requires your approval.");
                                }
                                ui.add_space(3.);
                                if self.session.is_some() {
                                    ui.weak("Disconnect before removing this pairing.");
                                } else {
                                    ui.weak("Remove the pairing on both computers to pair again automatically.");
                                    if ui.button("Forget computer").clicked() {
                                        self.forget_computer();
                                    }
                                }
                                });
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
        let Some(TransferResult::Completed {
            saved_to,
            summary,
            batches,
        }) = &self.result
        else {
            return;
        };
        let mut notes = Vec::new();
        if summary.reused_bytes > 0 {
            notes.push(format!(
                "Verified and reused {} from existing files.",
                size(summary.reused_bytes)
            ));
        }
        if summary.additional_renamed > 0 {
            notes.push(format!(
                "More renamed items ({})",
                summary.additional_renamed
            ));
        }
        if summary.additional_skipped > 0 {
            notes.push(format!(
                "More skipped items ({})",
                summary.additional_skipped
            ));
        }
        if summary.additional_renamed > 0 || summary.additional_skipped > 0 {
            notes.push("The receiving computer has the full list.".into());
        }

        // Each batch keeps its own destination, including separate approvals
        // in one queue. Only lay out the rows currently visible in the dialog.
        let items = batches
            .iter()
            .map(|batch| batch.items.len() + 2 + usize::from(batch.metrics.is_some()))
            .sum::<usize>();
        let count = items + notes.len() + summary.renamed.len() + summary.skipped.len();
        item_list(
            ui,
            egui::ScrollArea::vertical().id_salt("receipt"),
            count,
            height.min(count as f32 * ROW),
            |ui, mut index| {
                for batch in batches {
                    if index == 0 {
                        let from = if saved_to.is_some() {
                            batch.peer_name.as_str()
                        } else {
                            "this computer"
                        };
                        egui::Sides::new().height(ROW).shrink_left().show(
                            ui,
                            |ui| {
                                ui.add(
                                    egui::Label::new(emphasis(format!("From {from}"))).truncate(),
                                );
                            },
                            |ui| {
                                ui.weak(format!(
                                    "{}  ·  {}",
                                    item_count(batch.items.len()),
                                    size(batch.bytes)
                                ));
                            },
                        );
                        return;
                    }
                    if let Some(item) = batch.items.get(index - 1) {
                        transfer_item_row(ui, item);
                        return;
                    }
                    if index == batch.items.len() + 1 {
                        super::progress::location(
                            ui,
                            ROW,
                            "To",
                            batch.destination.as_deref().unwrap_or("Folder not shared"),
                            saved_to.is_none().then_some(batch.peer_name.as_str()),
                        );
                        return;
                    }
                    index -= batch.items.len() + 2;
                    if let Some(metrics) = &batch.metrics {
                        if index == 0 {
                            metrics.show(ui, ROW);
                            return;
                        }
                        index -= 1;
                    }
                }
                if let Some(note) = notes.get(index) {
                    detail_line(ui, note);
                } else if let Some(name) = summary.renamed.get(index - notes.len()) {
                    detail_line(ui, &format!("Renamed · {name}"));
                } else {
                    let name = &summary.skipped[index - notes.len() - summary.renamed.len()];
                    detail_line(ui, &format!("Skipped · {name}"));
                }
            },
        );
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
        if let Some(reason) = &report.usb_block {
            ui.colored_label(ui.visuals().error_fg_color, reason);
        }
        ui.label(usb_direct_transfer::CABLE_GUIDANCE);
        for check in &report.checks {
            if Some(&check.detail) == report.usb_block.as_ref() {
                continue;
            }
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
        ui.weak("Leave both fields blank for automatic pairing. If pairing fails, enter the cable interface or IP address.");
        if self.session.is_some() {
            ui.weak("Disconnect to change these settings.");
        }
        ui.add_enabled_ui(self.session.is_none() && !self.checking_peer, |ui| {
            let label = ui.label("Cable interface");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.interface_text)
                        .hint_text("Automatic")
                        .margin(egui::Margin::symmetric(7, 4))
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
                        .margin(egui::Margin::symmetric(7, 4))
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
                        "The other computer is unreachable.",
                    );
                    ui.label("Open the app on the other computer and check its cable address.");
                    ui.weak(error);
                }
            }
        }
    }

    fn saved_transfers_ui(&mut self, ui: &mut Ui, height: f32) {
        if self.destination.is_none() {
            ui.weak("Select the destination folder for the interrupted transfer.");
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
            ui.weak("To resume, ask the sender to resend the same files. Select this folder when you accept the transfer.");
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
        .max_height(height.max(0.))
        .min_scrolled_height(0.)
        .auto_shrink([false, true])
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

fn heading(ui: &mut Ui, title: &str) {
    ui.heading(RichText::new(title).strong());
}

fn section_title(ui: &mut Ui, title: &str) {
    ui.add(egui::Label::new(emphasis(title).size(15.)).truncate());
}

fn connection_status(ui: &mut Ui, color: Color32, title: String, hint: String, connected: bool) {
    let (dot, _) = ui.allocate_exact_size(vec2(9., 9.), egui::Sense::hover());
    let width = ui.available_width();
    let hint = ui.painter().layout(
        hint,
        TextStyle::Small.resolve(ui.style()),
        ui.visuals().weak_text_color(),
        width,
    );

    let gap = 9. + 2. * ui.spacing().item_spacing.x;
    let font = TextStyle::Button.resolve(ui.style());
    let text_color = ui.visuals().text_color();
    let mut full_title = None;
    let title = if connected {
        // Shorten only the name, keeping the connection state and cable details visible.
        let suffix = ui
            .painter()
            .layout_no_wrap(" connected".into(), font.clone(), text_color);
        let inline = width - hint.size().x - gap;
        let available = if inline >= 220. { inline } else { width };
        let name = elided_name(ui, &title, available - suffix.size().x - 3.);
        if name != title {
            full_title = Some(format!("{title} connected"));
        }
        format!("{name} connected")
    } else {
        title
    };
    let title = ui.painter().layout(title, font, text_color, width);

    // Keep the instruction together when a narrow window needs a second line.
    let label = if hint.text().is_empty() {
        ui.label(title)
    } else if title.size().x + hint.size().x + gap <= width {
        let label = ui.label(title);
        let (rule, _) = ui.allocate_exact_size(vec2(9., 14.), egui::Sense::hover());
        ui.painter().vline(
            rule.center().x,
            rule.y_range(),
            ui.visuals().widgets.noninteractive.bg_stroke,
        );
        ui.label(hint);
        label
    } else {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.;
            let label = ui.label(title);
            ui.label(hint);
            label
        })
        .inner
    };
    let y = label.rect.top() + ui.text_style_height(&TextStyle::Button) * 0.5;
    ui.painter()
        .circle_filled(egui::pos2(dot.center().x, y), 4., color);
    if let Some(full) = full_title {
        label.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &full));
        label.on_hover_text(full);
    }
}

fn centered_padding(available: f32, content: f32) -> f32 {
    ((available - content) * 0.5).max(0.0)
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
    let inline = ui.layout().main_dir() == egui::Direction::LeftToRight;
    let row = if inline && let Some(value) = value {
        let label = RichText::new(label).weak();
        let value = RichText::new(value).atom_shrink(true);
        egui::Button::new((leading, label, value, trailing))
    } else if inline {
        egui::Button::new((leading, RichText::new(label).small(), trailing))
    } else if let Some(value) = value {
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
                .min_size(vec2(
                    if inline { 0. } else { ui.available_width() },
                    ui.spacing().interact_size.y,
                ))
                .atom_ui(ui)
        })
        .inner;
    let muted = ui.visuals().weak_text_color();
    if let Some(rect) = button.rect(id) {
        draw_icon(
            ui,
            glyph,
            rect,
            if inline {
                ui.visuals().hyperlink_color
            } else {
                muted
            },
        );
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

/// Keep both the identifiable beginning and the extension of a long name.
fn elided_name(ui: &Ui, name: &str, width: f32) -> String {
    let font = TextStyle::Body.resolve(ui.style());
    ui.fonts_mut(|fonts| {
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
        // Paths prioritize the leaf name. A bare filename retains its prefix
        // as well as the extension when there is no room for the full text.
        let tail_space = if name.contains('/') { 0.65 } else { 0.36 };
        let mut tail = name.len();
        for (index, c) in name.char_indices().rev() {
            let next = used + fonts.glyph_width(&font, c);
            if next > space * tail_space {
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
    })
}

pub(super) fn file_label(ui: &mut Ui, name: &str) -> egui::Response {
    let font = TextStyle::Body.resolve(ui.style());
    let text = elided_name(ui, name, ui.available_width() - 2.);
    let mut job = egui::text::LayoutJob::default();
    let (parent, leaf) = text.split_at(text.rfind('/').map_or(0, |index| index + 1));
    if !parent.is_empty() {
        job.append(
            parent,
            0.,
            egui::TextFormat::simple(font.clone(), ui.visuals().weak_text_color()),
        );
    }
    job.append(
        leaf,
        0.,
        egui::TextFormat::simple(font, ui.visuals().text_color()),
    );
    let response = ui.add(egui::Label::new(job).truncate());
    if name != text {
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, name));
    }
    response
}

/// Files with the same number travel together. Move whole batches so that a
/// change of order cannot silently split a selection across approval prompts.
fn queue_position(ui: &mut Ui, position: usize, waiting: usize, first: bool) -> Option<usize> {
    let compact = ui.available_width() < 460.;
    let width = if compact { 38. } else { 68. };
    let number = position + 1;
    let label = if position == waiting {
        "New".into()
    } else if compact {
        format!("#{number}")
    } else {
        format!("Batch {number}")
    };
    let color = if position == waiting {
        ui.visuals().weak_text_color()
    } else {
        ui.visuals().hyperlink_color
    };
    ui.add_sized(
        vec2(width, ROW),
        egui::Label::new(RichText::new(label).small().color(color)).truncate(),
    );
    if waiting < 2 {
        return None;
    }
    ui.allocate_ui_with_layout(vec2(48., ROW), Layout::left_to_right(Align::Center), |ui| {
        ui.set_width(48.);
        if !first || position == waiting {
            return None;
        }
        ui.spacing_mut().item_spacing.x = 0.;
        ui.spacing_mut().button_padding.x = 2.;
        for (arrow, direction, target) in [
            (Icon::Up, "up", position.checked_sub(1)),
            (Icon::Down, "down", (number < waiting).then_some(number)),
        ] {
            let label = format!("Move transfer {number} {direction}");
            let button = ui
                .add_enabled_ui(target.is_some(), |ui| icon_only(ui, arrow, &label, 24.))
                .inner;
            if button.clicked() {
                return target;
            }
        }
        None
    })
    .inner
}

fn selection_row(ui: &mut Ui, path: &std::path::Path, item: &super::QueuedItem) -> bool {
    let name = display_name(path);
    let label = if item.show_parent {
        format!("Remove {}", usb_direct_transfer::display_path(path))
    } else {
        format!("Remove {name}")
    };
    let parent = path.parent().map(usb_direct_transfer::display_path);
    let preview = item.preview.size.get();
    item_row(
        ui,
        &name,
        parent.as_deref(),
        preview.copied().flatten(),
        item.kind,
        Some(&label),
        preview.is_none(),
    )
}

fn transfer_item_row(ui: &mut Ui, item: &super::TransferItem) {
    item_row(
        ui,
        &item.name,
        item.parent.as_deref(),
        item.size,
        SourceKind::Unspecified,
        None,
        false,
    );
}

/// One line per selected root, with its parent, file count and actual bytes.
/// Old preview-only offers may not include the size of each individual item.
fn item_row(
    ui: &mut Ui,
    name: &str,
    parent: Option<&str>,
    preview: Option<ItemSize>,
    fallback: SourceKind,
    remove: Option<&str>,
    calculating: bool,
) -> bool {
    let kind = match preview {
        Some(ItemSize::Folder { .. }) => SourceKind::Folder,
        Some(ItemSize::File(_)) => SourceKind::File,
        None => fallback,
    };
    let path = match parent.filter(|p| !p.is_empty()) {
        Some(p) => format!("{}/{name}", p.trim_end_matches('/')),
        None => name.to_owned(),
    };
    let compact = ui.available_width() < 405.;
    egui::Sides::new()
        .height(ROW)
        .shrink_left()
        .show(
            ui,
            |ui| {
                file_icon(ui, name, kind);
                file_label(ui, &path).on_hover_text(&path);
            },
            |ui| {
                let clicked =
                    remove.is_some_and(|label| icon_only(ui, Icon::Close, label, 26.).clicked());
                if let Some(info) = preview {
                    let bytes = info.bytes();
                    ui.label(RichText::new(size(bytes)).small())
                        .on_hover_text(format!("{bytes} bytes"));
                    if let ItemSize::Folder { files, .. } = info
                        && !compact
                    {
                        let noun = if files == 1 { "file" } else { "files" };
                        ui.label(RichText::new(format!("{files} {noun}")).small().weak());
                    }
                } else if remove.is_some() {
                    let label = if calculating {
                        "Calculating…"
                    } else {
                        "Size unavailable"
                    };
                    ui.label(RichText::new(label).small().weak());
                }
                clicked
            },
        )
        .1
}

fn item_list(
    ui: &mut Ui,
    scroll: egui::ScrollArea,
    count: usize,
    height: f32,
    mut row: impl FnMut(&mut Ui, usize),
) {
    ui.scope(|ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.;
        ui.spacing_mut().scroll.floating_allocated_width = 6.;
        let height = height.max(ROW);
        scroll
            .auto_shrink([false, false])
            .max_height(height)
            .min_scrolled_height(height)
            .show_rows(ui, ROW, count, |ui, range| {
                for index in range {
                    ui.push_id(index, |ui| {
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

pub(super) fn item_count(count: usize) -> String {
    if count == 1 {
        "1 item".into()
    } else {
        format!("{count} items")
    }
}
