//! Drive the real widgets at the smallest supported size, without hardware or a display.
use super::*;
use egui::accesskit::{Action, ActionRequest, Node, NodeId, Role, TreeUpdate};
use egui::{Event as Input, Modifiers};

struct Window {
    ctx: egui::Context,
    app: Desktop,
    size: egui::Vec2,
}

impl Window {
    fn new() -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let watch = LiveConnection {
            updates: mpsc::channel().1,
            stop: Arc::default(),
        };
        let app = Desktop::init(&ctx, None, None, watch);
        Self {
            ctx,
            app,
            size: egui::vec2(440.0, 420.0),
        }
    }

    fn draw(&mut self, events: Vec<Input>) -> TreeUpdate {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            events,
            ..Default::default()
        };
        self.ctx
            .run(input, |ctx| {
                self.app.draw(ctx, &eframe::Frame::_new_kittest())
            })
            .platform_output
            .accesskit_update
            .unwrap()
    }

    fn button(&mut self, label: &str) -> (NodeId, Node) {
        let button = self
            .draw(vec![])
            .nodes
            .into_iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
            .unwrap_or_else(|| panic!("missing button {label}"));
        let bounds = button.1.bounds().unwrap();
        assert!(
            bounds.x0 >= 0.0
                && bounds.y0 >= 0.0
                && bounds.x1 <= f64::from(self.size.x)
                && bounds.y1 <= f64::from(self.size.y),
            "{label} out of bounds: {bounds:?}"
        );
        button
    }

    fn click(&mut self, label: &str) {
        let (target, node) = self.button(label);
        assert!(!node.is_disabled(), "{label} is disabled");
        self.draw(vec![Input::AccessKitActionRequest(ActionRequest {
            action: Action::Click,
            target,
            data: None,
        })]);
    }

    fn answer(&mut self, kind: Pick, paths: &[&str]) {
        self.app
            .picker
            .answer(kind, paths.iter().map(PathBuf::from).collect());
        self.app.update_picker(&self.ctx);
    }

    fn open_shortcut(&mut self, modifiers: Modifiers) {
        self.key(egui::Key::O, modifiers);
    }

    fn key(&mut self, key: egui::Key, modifiers: Modifiers) {
        self.draw(vec![Input::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }]);
    }
}

#[test]
fn staged_items_can_be_edited_before_connecting_or_sending() {
    let mut window = Window::new();
    let send = format!("Send to {OTHER_COMPUTER}");
    window.click("Choose files");
    window.answer(Pick::Files, &["/tmp/Notes.pdf", "/tmp/Letter 1.txt"]);
    window.click("Add folders");
    window.answer(Pick::Folders, &["/tmp/Photos", "/tmp/Projects"]);
    window.click("Add files");
    window.answer(Pick::Files, &["/tmp/Notes.pdf"]);
    window
        .app
        .add_paths(vec!["/tmp/Photos".into()], SourceKind::Unspecified);
    assert_eq!(window.app.queued.len(), 4);
    assert_eq!(
        window.app.queued[Path::new("/tmp/Photos")].kind,
        SourceKind::Folder
    );
    assert!(window.app.session.is_none());
    assert!(window.button(&send).1.is_disabled());
    window.app.pairing = Pairing::Paired;
    assert!(!window.button(&send).1.is_disabled());
    window.click("Remove Photos");
    assert_eq!(window.app.queued.len(), 3);
    assert!(!window.app.queued.contains_key(Path::new("/tmp/Photos")));
    window.click("Clear all");
    assert!(window.app.queued.is_empty());
    window.click("Choose folders");
    window.answer(Pick::Folders, &[]);
    assert!(window.app.queued.is_empty());
}

#[test]
fn picker_completion_does_not_send_or_accept_an_incoming_offer() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.open_shortcut(Modifiers::COMMAND | Modifiers::SHIFT);
    window.app.incoming = Some(Incoming {
        names: vec!["Photo.jpg".into()],
        bytes: 45,
    });
    assert!(window.button("Decline").1.is_disabled());
    window.answer(Pick::Folders, &["/tmp/Photos"]);
    window.click("Choose save folder…");
    let folder = tempfile::tempdir().unwrap();
    window.answer(Pick::Destination, &[folder.path().to_str().unwrap()]);
    assert_eq!(window.app.destination.as_deref(), Some(folder.path()));
    assert!(!window.button("Accept transfer").1.is_disabled());
    assert!(window.app.incoming.is_some());
    assert_eq!(window.app.queued.len(), 1);
    assert!(!window.app.sending() && !window.app.receiving);
    assert!(window.app.error.is_none());
    window.open_shortcut(Modifiers::COMMAND);
    assert!(!window.app.picker.is_open());
}

#[test]
fn cancel_keeps_the_batch_and_the_save_folder_separate() {
    let mut window = Window::new();
    window.open_shortcut(Modifiers::COMMAND);
    window.answer(Pick::Files, &["/tmp/Notes.pdf"]);
    window.click("Settings");
    let name = "A long folder name that must leave room for the setting label and arrow".repeat(2);
    window.app.destination = Some(PathBuf::from(&name));
    window.click(&format!("Save folder {name}"));
    window.answer(Pick::Destination, &[]);
    assert_eq!(window.app.destination.as_deref(), Some(Path::new(&name)));
    window.click("Transfers");
    window.click("Add files");
    window.answer(Pick::Files, &[]);
    assert_eq!(window.app.queued.len(), 1);
    assert!(window.app.queued.contains_key(Path::new("/tmp/Notes.pdf")));
}

#[test]
fn compact_window_keeps_both_pickers_and_large_batch_actions_in_view() {
    let mut window = Window::new();
    // Minimum window at 125% zoom.
    window.size /= 1.25;
    window.button("Choose files");
    window.button("Choose folders");
    window.app.pairing = Pairing::Paired;
    window.button("Choose folders");
    let send = format!("Send to {OTHER_COMPUTER}");
    window.app.add_paths(vec!["One".into()], SourceKind::Folder);
    let send_bounds = window.button(&send).1.bounds().unwrap();
    let names: Vec<_> = (0..1000)
        .map(|i| format!("A very long file name from another folder {i}.txt"))
        .collect();
    window
        .app
        .add_paths(names.iter().map(PathBuf::from).collect(), SourceKind::File);
    window.button("Clear all");
    window.button("Add files");
    window.button("Add folders");
    let large_batch = window.button(&send).1.bounds().unwrap();
    assert_eq!(large_batch.y0, send_bounds.y0);
    assert!((large_batch.x1 - send_bounds.x1).abs() < 1.0);
    window.app.incoming = Some(Incoming { names, bytes: 1000 });
    window.app.destination = Some("/tmp/Downloads".into());
    window.button("Save folder Downloads");
    window.button("Accept transfer");
    window.button("Decline");
}

#[test]
fn matching_filenames_can_be_removed_individually() {
    let mut window = Window::new();
    window.app.add_paths(
        vec![
            "/A/report.pdf".into(),
            "/B/report.pdf".into(),
            "/A/photo.jpg".into(),
        ],
        SourceKind::File,
    );
    window.button("Remove /A/report.pdf");
    window.button("Remove photo.jpg");
    window.click("Remove /B/report.pdf");
    window.button("Remove report.pdf");
    assert!(window.app.queued.contains_key(Path::new("/A/report.pdf")));
    assert!(!window.app.queued.contains_key(Path::new("/B/report.pdf")));
}

#[test]
fn disconnection_restores_the_selection_and_keeps_new_drops_for_review() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.add_paths(
        vec!["/A/Trip".into(), "/A/Notes".into()],
        SourceKind::Folder,
    );
    window.app.offered = std::mem::take(&mut window.app.queued);
    window.app.add_paths(
        vec!["/B/Trip".into(), "/A/Notes".into()],
        SourceKind::Unspecified,
    );
    window.app.disconnect(&window.ctx);
    assert!(!window.app.sending());
    assert_eq!(
        window.app.queued[Path::new("/A/Notes")].kind,
        SourceKind::Folder
    );
    let paths: Vec<_> = window.app.queued.keys().map(PathBuf::as_path).collect();
    assert_eq!(
        paths,
        [
            Path::new("/A/Trip"),
            Path::new("/A/Notes"),
            Path::new("/B/Trip")
        ]
    );
    assert!(
        window
            .button(&format!("Send to {OTHER_COMPUTER}"))
            .1
            .is_disabled()
    );
    window.click("Remove /B/Trip");
    window.button("Remove Trip");
}

#[test]
fn settings_shortcuts_return_to_the_same_selection() {
    let mut window = Window::new();
    window
        .app
        .add_paths(vec!["/A/Trip".into()], SourceKind::Folder);
    window.key(egui::Key::Comma, Modifiers::COMMAND);
    window.click("Pairing mode Automatic");
    window.button("Done");
    window.key(egui::Key::Escape, Modifiers::NONE);
    assert!(window.app.detail.is_none());
    window.button("Transfers");
    window.key(egui::Key::Escape, Modifiers::NONE);
    window.button("Remove Trip");
}

#[test]
fn unplugging_preserves_receipts_and_explains_interrupted_transfers() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.result = Some(TransferResult::Completed {
        saved_to: Some("/tmp/Downloads".into()),
        summary: Summary::default(),
    });
    let cause = "Broken pipe (os error 32)";
    window.app.session_error(cause.into());
    window.app.disconnect(&window.ctx);
    assert!(window.app.error.is_none());
    assert_eq!(window.app.session_detail.as_deref(), Some(cause));
    window.button("Open folder");

    window.app.pairing = Pairing::Paired;
    window.app.incoming = Some(Incoming {
        names: vec!["Return".into()],
        bytes: 1024,
    });
    window.app.session_error(cause.into());
    window.app.disconnect(&window.ctx);
    assert!(window.app.result.is_none());
    assert!(
        window
            .app
            .error
            .as_ref()
            .unwrap()
            .contains("ask the sender")
    );
    window.click("Dismiss error");

    window.app.pairing = Pairing::Paired;
    window
        .app
        .add_paths(vec!["/tmp/Trip".into()], SourceKind::Folder);
    window.app.offered = std::mem::take(&mut window.app.queued);
    window.app.session_error(cause.into());
    window.app.disconnect(&window.ctx);
    assert!(
        window
            .app
            .error
            .as_ref()
            .unwrap()
            .contains("send the selection again")
    );
    window.button("Remove Trip");
    window.click("Dismiss error");
    assert!(window.app.error.is_none());
}

#[test]
fn reopening_or_reconnecting_cannot_redirect_an_open_picker() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.click("Choose files");
    window.open_shortcut(Modifiers::COMMAND | Modifiers::SHIFT);
    window.app.disconnect(&window.ctx);
    window.app.pairing = Pairing::Paired;
    window.answer(Pick::Files, &["/tmp/Notes.pdf"]);
    assert_eq!(window.app.queued.len(), 1);
    assert!(!window.app.sending());
    assert!(window.app.error.is_none());
}

#[test]
fn compact_settings_keeps_a_return_path_to_pending_offers() {
    let mut window = Window::new();
    window.size /= 1.25;
    window.app.pairing = Pairing::Paired;
    window.app.active_transport = Some(Transport::Thunderbolt);
    window.app.destination = Some("/tmp/Downloads".into());
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        window.ctx.set_theme(theme);
        window.button("Disconnect");
        window.button("Save folder Downloads");
        window.app.incoming = Some(Incoming {
            names: vec!["Trip.jpg".into()],
            bytes: 1024,
        });
        window.click("Settings");
        let back = window.button("Back (1)").1.bounds().unwrap();
        // Hit-test the actual button. An accessibility click by node ID can
        // activate it even if another widget intercepted the pointer.
        let pos = egui::pos2(
            (back.x0 + back.x1) as f32 / 2.,
            (back.y0 + back.y1) as f32 / 2.,
        );
        window.draw(vec![Input::PointerMoved(pos)]);
        for pressed in [true, false] {
            window.draw(vec![Input::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: Modifiers::NONE,
            }]);
        }
        assert!(window.app.page == Page::Transfers);
        window.button("Accept transfer");
        window.button("Decline");
        assert!(!window.app.receiving);
        window.app.incoming = None;
    }
}
