//! Drive the real widgets at the smallest supported size, without hardware or a display.
use super::*;
use egui::accesskit::{Action, ActionRequest, Node, NodeId, Role, TreeUpdate};
use egui::{Event as Input, Modifiers};

fn incoming(names: Vec<String>, bytes: u64) -> TransferInfo {
    TransferInfo {
        peer_name: OTHER_COMPUTER.into(),
        items: names
            .into_iter()
            .map(|name| TransferItem {
                name,
                parent: None,
                size: None,
            })
            .collect(),
        bytes,
        destination: None,
        metrics: None,
    }
}

struct Window {
    ctx: egui::Context,
    app: Desktop,
    size: egui::Vec2,
}

impl Window {
    fn expect_send(&mut self, expected: &[&str]) {
        let Some(Command::Send(paths)) = self.app.next_send() else {
            panic!("Expected a send for {expected:?}");
        };
        assert_eq!(
            paths.iter().map(SelectedSource::path).collect::<Vec<_>>(),
            expected.iter().map(Path::new).collect::<Vec<_>>()
        );
        // Repainting during scanning, approval or copying cannot submit twice.
        assert!(self.app.next_send().is_none());
    }

    fn finish_send(&mut self, summary: Summary) {
        let names = self.app.offered.keys().map(|p| display_name(p)).collect();
        self.app.active_batch = Some(incoming(names, 0));
        self.app.complete_transfer(&self.ctx, false, summary);
    }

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
            size: MIN_SIZE,
        }
    }

    fn draw(&mut self, events: Vec<Input>) -> TreeUpdate {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            events,
            ..Default::default()
        };
        let output = self.ctx.run(input, |ctx| {
            self.app.draw(ctx, &eframe::Frame::_new_kittest())
        });
        // Apply native size requests on the following frame, like the window manager.
        for command in &output.viewport_output[&egui::ViewportId::ROOT].commands {
            if let egui::ViewportCommand::InnerSize(size) = command {
                self.size = *size;
            }
        }
        output.platform_output.accesskit_update.unwrap()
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
        self.click_id(target);
    }

    fn click_id(&mut self, target: NodeId) {
        self.draw(vec![Input::AccessKitActionRequest(ActionRequest {
            action: Action::Click,
            target,
            data: None,
        })]);
    }

    fn choose_sources(&mut self) {
        self.click("Add items");
        if !cfg!(target_os = "macos") {
            let shortcut = self.ctx.format_shortcut(&view::SOURCES);
            self.click(&format!("Files {shortcut}"));
        }
    }

    fn choose_folders(&mut self) {
        if cfg!(target_os = "macos") {
            self.open_shortcut(Modifiers::COMMAND | Modifiers::SHIFT);
        } else {
            self.click("Add items");
            let shortcut = self.ctx.format_shortcut(&view::FOLDERS);
            self.click(&format!("Folders {shortcut}"));
        }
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
fn queue_waits_for_start_and_advances_one_batch_per_receipt() {
    let mut window = Window::new();
    window.size = MIN_SIZE;
    window.choose_sources();
    window.answer(
        Pick::Sources,
        &["/A/notes.pdf", "/A/photo.jpg", "/A/notes.pdf"],
    );
    window.click("Add to queue");
    window.choose_folders();
    window.answer(Pick::Folders, &["/B/Trip"]);
    window.click("Add to queue");
    assert!(window.button("Start queue").1.is_disabled());
    window.app.pairing = Pairing::Paired;
    assert!(window.app.next_send().is_none());
    window.click("Start queue");
    window.expect_send(&["/A/notes.pdf", "/A/photo.jpg"]);
    window.app.awaiting_approval = true;
    window.button("Queue (1)");
    window.button("Cancel transfer");
    window.choose_sources();
    window.answer(Pick::Sources, &["/C/later.txt"]);
    assert_eq!(window.app.queue.waiting.len(), 1);
    window.click("Add to queue");
    window.button("Queue (2)");
    assert!(window.app.next_send().is_none());
    window.finish_send(Summary {
        skipped: vec!["ignored".into()],
        ..Summary::default()
    });
    window.expect_send(&["/B/Trip"]);
    assert!(!window.app.awaiting_approval);
    window.finish_send(Summary::default());
    window.expect_send(&["/C/later.txt"]);
    window.finish_send(Summary::default());
    assert!(window.app.next_send().is_none());
    assert!(!window.app.queue.running && !window.app.sending());
    let Some(TransferResult::Completed {
        batches, summary, ..
    }) = &window.app.result
    else {
        panic!("Missing queue receipt");
    };
    assert_eq!(batches.len(), 3);
    assert_eq!(batches[0].items.len(), 2);
    assert_eq!(batches[2].items[0].name, "later.txt");
    assert_eq!(summary.skipped, ["ignored"]);
    window.click("Details");
    window.button("Done");
}

#[test]
fn editing_the_waiting_list_never_changes_the_active_batch() {
    let mut window = Window::new();
    window.size = MIN_SIZE;
    window.app.pairing = Pairing::Paired;
    window
        .app
        .add_paths(vec!["active".into()], SourceKind::Folder);
    window.click(&format!("Send to {OTHER_COMPUTER}"));
    window.expect_send(&["active"]);
    for names in [&["first"][..], &["second", "third"]] {
        window.open_shortcut(Modifiers::COMMAND);
        window.answer(Pick::Sources, names);
        window.click("Add to queue");
    }
    window.click("Queue (2)");
    window.click("Move transfer 2 up");
    window.click("Remove second");
    assert_eq!(
        window.app.queue.waiting[0].first().unwrap().0,
        Path::new("third")
    );
    window.click("Pause queue");
    window.click("Back to transfer");
    window.click("Queue (2)");
    window.click("Resume queue");
    window.click("Remove first");
    window.click("Clear all");
    assert!(window.app.queue.waiting.is_empty());
    assert_eq!(window.app.offered.len(), 1);
    assert!(window.app.offered.contains_key(Path::new("active")));
    window.key(egui::Key::Escape, Modifiers::NONE);
    window.button("Cancel transfer");
}

#[test]
fn starting_a_batch_cannot_redirect_a_click_to_the_next_file() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    for name in ["one", "two", "three", "four"] {
        window.app.add_paths(vec![name.into()], SourceKind::File);
        window.click("Add to queue");
    }
    window.click("Start queue");
    window.expect_send(&["one"]);
    window.click("Queue (3)");
    let remove_two = window.button("Remove two").0;
    window.finish_send(Summary::default());
    window.expect_send(&["two"]);
    window.click_id(remove_two);
    assert_eq!(window.app.queue.waiting.len(), 2);
    window.button("Remove three");
    window.button("Remove four");
}

#[test]
fn queueing_at_the_end_of_a_transfer_cannot_activate_send() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.add_paths(vec!["one".into()], SourceKind::File);
    window.click(&format!("Send to {OTHER_COMPUTER}"));
    window.expect_send(&["one"]);
    window.app.add_paths(vec!["two".into()], SourceKind::File);
    let add_to_queue = window.button("Add to queue").0;
    window.finish_send(Summary::default());
    assert!(window.app.next_send().is_none());
    window.click_id(add_to_queue);
    assert!(window.app.next_send().is_none());
    assert!(window.app.queued.contains_key(Path::new("two")));
}

#[test]
fn failed_batches_stay_at_the_front_and_reconnection_requires_a_new_start() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window
        .app
        .add_paths(vec!["first".into()], SourceKind::Folder);
    window.click("Add to queue");
    window
        .app
        .add_paths(vec!["second".into()], SourceKind::Folder);
    window.click("Send all");
    window.expect_send(&["first"]);
    window
        .app
        .add_paths(vec!["draft".into()], SourceKind::Unspecified);
    window.app.session_error(SessionError::Declined);
    assert!(window.app.next_send().is_none());
    assert_eq!(window.app.queue.waiting.len(), 2);
    window.click("Dismiss error");
    window.click("Remove draft");
    window.click("Start queue");
    window.expect_send(&["first"]);
    window.app.disconnect(&window.ctx);
    window.app.pairing = Pairing::Paired;
    assert!(window.app.next_send().is_none());
    window.click("Remove first");
    window.click("Start queue");
    window.expect_send(&["second"]);
    // Even the last queued batch stays separate from newly dropped files.
    window
        .app
        .add_paths(vec!["new".into()], SourceKind::Unspecified);
    window.app.session_error(SessionError::Declined);
    assert!(window.app.next_send().is_none());
    assert_eq!(window.app.queue.waiting.len(), 1);
    assert_eq!(window.app.queue.waiting[0].len(), 1);
    assert!(window.app.queue.waiting[0].contains_key(Path::new("second")));
    assert!(window.app.queued.contains_key(Path::new("new")));
    window.click("Remove new");
    window.click("Start queue");
    window.expect_send(&["second"]);
}

#[test]
fn dispatch_keeps_the_snapshot_from_when_the_item_entered_the_queue() {
    let mut window = Window::new();
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("queued.txt");
    std::fs::write(&file, b"old").unwrap();
    window.app.add_paths(vec![file.clone()], SourceKind::File);
    window.app.enqueue_selection();
    std::fs::write(&file, b"new copy").unwrap();
    window.app.pairing = Pairing::Paired;
    window.app.send_selection();
    let Some(Command::Send(batch)) = window.app.next_send() else {
        panic!("Expected the queued selection");
    };
    assert_eq!(batch[0].preview(None, || false).unwrap(), ItemSize::File(3));
    assert_eq!(ItemSize::read(&file, || false).unwrap(), ItemSize::File(8));
}

#[test]
fn a_change_pauses_the_queue_and_explains_how_to_reselect() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    for name in ["first.txt", "next.txt"] {
        window.app.add_paths(vec![name.into()], SourceKind::File);
        window.click("Add to queue");
    }
    window.click("Start queue");
    window.expect_send(&["first.txt"]);
    window
        .app
        .session_error(SessionError::SelectionChanged("first.txt".into()));
    assert!(window.app.next_send().is_none());
    let tree = window.draw(vec![]);
    visible(
        &tree,
        "Queue paused. Remove and re-add “first.txt” because it changed.",
    );
    window.click("Remove first.txt");
    window.click("Start queue");
    window.expect_send(&["next.txt"]);
}

#[test]
fn a_long_missing_path_leaves_the_queue_and_retry_controls_in_view() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    let missing = format!("/{}missing.txt", "long directory/".repeat(40));
    window
        .app
        .add_paths(vec![missing.clone().into()], SourceKind::File);
    window.click("Add to queue");
    window.app.add_paths(vec!["later".into()], SourceKind::File);
    window.click("Send all");
    window.expect_send(&[&missing]);
    window.app.session_error(SessionError::Unreadable {
        path: missing.into(),
        cause: "No such file or directory".into(),
    });
    assert!(window.app.next_send().is_none());
    window.button("Remove later");
    window.button("Start queue");
    window.click("Remove missing.txt");
    window.click("Start queue");
    window.expect_send(&["later"]);
}

#[test]
fn pause_finishes_only_the_current_batch_and_retry_keeps_the_rest() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    for name in ["one", "two", "three"] {
        window.app.add_paths(vec![name.into()], SourceKind::File);
        window.click("Add to queue");
    }
    window.click("Start queue");
    window.expect_send(&["one"]);
    window.click("Queue (2)");
    window.click("Pause queue");
    window.finish_send(Summary::default());
    assert!(window.app.next_send().is_none());
    window.click("Start queue");
    // The session closed between clicking Start and submitting the command.
    window.app.advance_queue();
    assert!(window.app.error.is_some());
    assert!(window.app.next_send().is_none());
    window.click("Start queue");
    window.expect_send(&["two"]);
    window.finish_send(Summary::default());
    window.expect_send(&["three"]);
    window.app.session_error(SessionError::Declined);
    assert!(
        window
            .draw(vec![])
            .nodes
            .iter()
            .all(|(_, node)| node.label() != Some("Details"))
    );
    window.button("Start queue");
    window.click("Dismiss error");
    window.button("Details");
    window.button("Start queue");
}

#[test]
fn adding_behind_a_receive_waits_for_approval_and_completion() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.receiving = true;
    window.app.destination = Some(PathBuf::from("/downloads"));
    window.app.add_paths(vec!["after".into()], SourceKind::File);
    window.click("Add to queue");
    window.button("Queue (1)");
    assert!(window.app.next_send().is_none());
    window
        .app
        .complete_transfer(&window.ctx, true, Summary::default());
    window.expect_send(&["after"]);
    window.finish_send(Summary::default());
    assert!(matches!(&window.app.result,
        Some(TransferResult::Completed { saved_to: None, batches, .. }) if batches.len() == 1
    ));
}

#[test]
fn receiving_between_sends_preserves_the_outgoing_receipts() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    for name in ["one", "two"] {
        window.app.add_paths(vec![name.into()], SourceKind::File);
        window.click("Add to queue");
    }
    window.click("Start queue");
    window.expect_send(&["one"]);
    window.finish_send(Summary {
        reused_bytes: 25,
        ..Default::default()
    });
    window.expect_send(&["two"]);
    // The protocol gives the other side a turn between outgoing offers.
    window.app.receiving = true;
    window.app.active_batch = Some(incoming(vec!["reply".into()], 10));
    window.app.destination = Some(PathBuf::from("/downloads"));
    window.app.complete_transfer(
        &window.ctx,
        true,
        Summary {
            reused_bytes: 10,
            ..Default::default()
        },
    );
    assert!(window.app.offered.contains_key(Path::new("two")));
    window.finish_send(Summary {
        reused_bytes: 5,
        ..Default::default()
    });
    let Some(TransferResult::Completed {
        batches,
        summary,
        saved_to,
    }) = &window.app.result
    else {
        panic!("Missing queue receipt");
    };
    assert!(saved_to.is_none());
    assert_eq!(summary.reused_bytes, 30);
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].items[0].name, "one");
    assert_eq!(batches[1].items[0].name, "two");
}

#[test]
fn paused_batches_and_unconfirmed_drops_do_not_follow_an_incoming_transfer() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window
        .app
        .add_paths(vec!["waiting".into()], SourceKind::Folder);
    window.click("Add to queue");
    window.app.receiving = true;
    window
        .app
        .add_paths(vec!["draft".into()], SourceKind::Unspecified);
    window
        .app
        .complete_transfer(&window.ctx, true, Summary::default());
    assert!(window.app.next_send().is_none());
    window.click("Remove draft");
    window.click("Start queue");
    window.app.incoming = Some(TransferInfo {
        peer_name: OTHER_COMPUTER.into(),
        items: vec![],
        bytes: 0,
        destination: None,
        metrics: None,
    });
    assert!(window.app.next_send().is_none());
    window.app.incoming = None;
    window.app.receiving = true;
    assert!(window.app.next_send().is_none());
    window
        .app
        .complete_transfer(&window.ctx, true, Summary::default());
    window.expect_send(&["waiting"]);
}

#[test]
fn staged_items_can_be_edited_before_connecting_or_sending() {
    let mut window = Window::new();
    let send = format!("Send to {OTHER_COMPUTER}");
    window.choose_sources();
    window.answer(Pick::Sources, &["/tmp/Notes.pdf", "/tmp/Letter 1.txt"]);
    window.choose_folders();
    window.answer(Pick::Folders, &["/tmp/Photos", "/tmp/Projects"]);
    window.choose_sources();
    window.answer(Pick::Sources, &["/tmp/Notes.pdf"]);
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
    window.choose_folders();
    window.answer(Pick::Folders, &[]);
    assert!(window.app.queued.is_empty());
}

#[test]
#[cfg(not(target_os = "macos"))]
fn dismissing_the_add_menu_preserves_the_selection_and_shortcuts() {
    let mut window = Window::new();
    window
        .app
        .add_paths(vec!["/tmp/Trip".into()], SourceKind::Folder);
    window.click("Add items");
    assert!(egui::Popup::is_any_open(&window.ctx));
    assert!(!window.app.picker.is_open());
    window.key(egui::Key::Escape, Modifiers::NONE);
    assert!(!egui::Popup::is_any_open(&window.ctx));
    window.button("Remove Trip");
    window.open_shortcut(Modifiers::COMMAND);
    assert!(window.button("Add items").1.is_disabled());
    window.answer(Pick::Sources, &["/tmp/Report.pdf"]);
    window.button("Remove Trip");
    window.button("Remove Report.pdf");
}

#[test]
fn one_drop_stages_a_mix_of_files_and_folders_for_review() {
    use eframe::App as _;

    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Notes.txt");
    let folder = dir.path().join("Photos");
    std::fs::write(&file, "Example").unwrap();
    std::fs::create_dir(&folder).unwrap();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, window.size)),
        dropped_files: [file, folder]
            .into_iter()
            .map(|path| egui::DroppedFile {
                path: Some(path),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let _ = window.ctx.run(input, |ctx| {
        window.app.update(ctx, &mut eframe::Frame::_new_kittest());
    });
    assert_eq!(window.app.queued.len(), 2);
    assert!(!window.app.sending() && !window.app.picker.is_open());
    window.button("Remove Notes.txt");
    window.button("Remove Photos");
    window.button("Add items");
}

#[test]
fn picker_completion_does_not_send_or_accept_an_incoming_offer() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.open_shortcut(Modifiers::COMMAND | Modifiers::SHIFT);
    window.app.incoming = Some(incoming(vec!["Photo.jpg".into()], 45));
    assert!(window.button("Decline").1.is_disabled());
    window.answer(Pick::Folders, &["/tmp/Photos"]);
    assert!(!window.button("Decline").1.is_disabled());
    assert!(window.button("Accept transfer").1.is_disabled());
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
    window.answer(Pick::Sources, &["/tmp/Notes.pdf"]);
    window.click("Settings");
    let name = "A long folder name that must leave room for the setting label and arrow".repeat(2);
    window.app.destination = Some(PathBuf::from(&name));
    window.click(&format!("Save folder {name}"));
    window.answer(Pick::Destination, &[]);
    assert_eq!(window.app.destination.as_deref(), Some(Path::new(&name)));
    window.click("Transfers");
    window.choose_sources();
    window.answer(Pick::Sources, &[]);
    assert_eq!(window.app.queued.len(), 1);
    assert!(window.app.queued.contains_key(Path::new("/tmp/Notes.pdf")));
}

#[test]
fn compact_window_keeps_picker_and_large_batch_actions_in_view() {
    let mut window = Window::new();
    // Minimum window at 125% zoom.
    window.size /= 1.25;
    window.choose_sources();
    window.answer(Pick::Sources, &[]);
    window.app.pairing = Pairing::Paired;
    window.choose_folders();
    window.answer(Pick::Folders, &[]);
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
    window.choose_folders();
    window.answer(Pick::Folders, &[]);
    let large_batch = window.button(&send).1.bounds().unwrap();
    assert_eq!(large_batch.y0, send_bounds.y0);
    assert!((large_batch.x1 - send_bounds.x1).abs() < 1.0);
    window.app.incoming = Some(incoming(names, 1000));
    window.app.destination = Some("/tmp/Downloads".into());
    window.button("Save to /tmp/Downloads");
    window.button("Accept transfer");
    window.button("Decline");
}

#[test]
fn incoming_decisions_stay_together_and_clear_of_the_save_path() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.incoming = Some(incoming(vec!["Photo.jpg".into()], 45));
    let path = "/home/user/Downloads/Projects/Photos from the weekend in the mountains";
    window.app.destination = Some(path.into());
    let save = format!("Save to {path}");
    for (size, stacked) in [
        (DEFAULT_SIZE, false),
        (DEFAULT_SIZE / 1.25, false),
        (MIN_SIZE, true),
        (MIN_SIZE / 1.25, true),
    ] {
        window.size = size;
        let folder = window.button(&save).1.bounds().unwrap();
        let decline = window.button("Decline").1.bounds().unwrap();
        let accept = window.button("Accept transfer").1.bounds().unwrap();
        assert_eq!(decline.y0, accept.y0);
        assert!(decline.x1 < accept.x0);
        assert!(accept.x1 > f64::from(size.x) - 16.);
        if stacked {
            assert!(folder.y1 < decline.y0);
        } else {
            assert!(folder.x1 < decline.x0);
            assert_eq!(folder.y0 + folder.y1, accept.y0 + accept.y1);
        }
    }
    window.click(&save);
    assert!(window.button("Accept transfer").1.is_disabled());
    assert!(window.button("Decline").1.is_disabled());
    window.answer(Pick::Destination, &[]);
    assert_eq!(window.app.destination.as_deref(), Some(Path::new(path)));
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
fn verified_reuse_has_a_receipt_even_without_renamed_or_skipped_files() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.result = Some(TransferResult::Completed {
        batches: Vec::new(),
        saved_to: Some("/tmp/Downloads".into()),
        summary: Summary {
            reused_bytes: 5 << 30,
            ..Summary::default()
        },
    });
    window.click("Details");
    window.button("Done");
    assert!(window.draw(vec![]).nodes.iter().any(|(_, node)| {
        node.label()
            .into_iter()
            .chain(node.value())
            .any(|s| s.contains("5.00 GiB"))
    }));
    window.click("Done");
    window.button("Open folder");
}

#[test]
fn unplugging_preserves_receipts_and_explains_interrupted_transfers() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.result = Some(TransferResult::Completed {
        batches: Vec::new(),
        saved_to: Some("/tmp/Downloads".into()),
        summary: Summary::default(),
    });
    let cause = "Broken pipe (os error 32)";
    window
        .app
        .session_error(SessionError::ConnectionLost(cause.into()));
    window.app.disconnect(&window.ctx);
    assert!(window.app.error.is_none());
    assert_eq!(window.app.session_detail.as_deref(), Some(cause));
    window.button("Open folder");

    window.app.pairing = Pairing::Paired;
    window.app.incoming = Some(incoming(vec!["Return".into()], 1024));
    window
        .app
        .session_error(SessionError::ConnectionLost(cause.into()));
    window.app.disconnect(&window.ctx);
    assert!(window.app.result.is_none());
    assert!(
        window
            .app
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("ask the sender")
    );
    window.click("Dismiss error");

    window.app.pairing = Pairing::Paired;
    window
        .app
        .add_paths(vec!["/tmp/Trip".into()], SourceKind::Folder);
    window.app.offered = std::mem::take(&mut window.app.queued);
    window
        .app
        .session_error(SessionError::ConnectionLost(cause.into()));
    window.app.disconnect(&window.ctx);
    assert!(
        window
            .app
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("send the selection again")
    );
    window.button("Remove Trip");
    window.click("Dismiss error");
    assert!(window.app.error.is_none());
}

#[test]
fn wrapped_disconnect_restores_the_selection_and_shows_recovery_advice() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window
        .app
        .add_paths(vec!["Trip".into()], SourceKind::Folder);
    window.app.send_selection();
    window.expect_send(&["Trip"]);
    let error = anyhow::Error::from(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "localized socket detail",
    ))
    .context("Sending files failed");
    let detail = format!("{error:#}");
    window.app.session_error(error.into());
    window.app.disconnect(&window.ctx);
    assert_eq!(window.app.session_detail.as_deref(), Some(detail.as_str()));
    assert!(
        window
            .app
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("send the selection again")
    );
    window.button("Remove Trip");
}

#[test]
fn reopening_or_reconnecting_cannot_redirect_an_open_picker() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.choose_sources();
    window.open_shortcut(Modifiers::COMMAND | Modifiers::SHIFT);
    window.app.disconnect(&window.ctx);
    window.app.pairing = Pairing::Paired;
    window.answer(Pick::Sources, &["/tmp/Notes.pdf"]);
    assert_eq!(window.app.queued.len(), 1);
    assert!(!window.app.sending());
    assert!(window.app.error.is_none());
}

#[test]
fn connection_and_transfer_labels_follow_the_current_peer() {
    let mut window = Window::new();
    window.size = DEFAULT_SIZE;
    window.app.pairing = Pairing::Paired;
    window.app.active_transport = Some(Transport::Usb2);
    window.app.peer_name = Some("Zoë’s MacBook Pro".into());
    window
        .app
        .add_paths(vec!["clip.mov".into()], SourceKind::File);
    let tree = window.draw(vec![]);
    visible(&tree, "Zoë’s MacBook Pro connected");
    visible(&tree, "USB 2 · Encrypted");
    window.button("Send to Zoë’s MacBook Pro");
    window.app.disconnect(&window.ctx);
    hidden(&window.draw(vec![]), "Zoë");
    window.app.pairing = Pairing::Paired;
    visible(&window.draw(vec![]), &format!("{OTHER_COMPUTER} connected"));
    window.app.peer_name = Some("Studio".into());
    window.app.incoming = Some(TransferInfo {
        peer_name: "Studio".into(),
        ..incoming(vec!["Notes".into()], 12)
    });
    let tree = window.draw(vec![]);
    visible(&tree, "Studio connected");
    visible(&tree, "From Studio");
    hidden(&tree, "Zoë");
}

#[test]
fn long_computer_names_leave_the_link_and_actions_in_view() {
    let mut window = Window::new();
    let name = "Studio workstation ".repeat(12);
    window.app.pairing = Pairing::Paired;
    window.app.peer_name = Some(name.clone());
    window.app.active_transport = Some(Transport::Usb3(usb_direct_transfer::Usb3Speed::Gbps10));
    window
        .app
        .add_paths(vec!["one".into(), "two".into()], SourceKind::File);
    for width in [352., 440., 520., 600., 680.] {
        window.size.x = width;
        let disconnect = window.button("Disconnect").1.bounds().unwrap();
        let tree = window.draw(vec![]);
        let title = visible(&tree, &format!("{name} connected"))
            .bounds()
            .unwrap();
        let link = visible(&tree, "USB 3 (10 Gbps)").bounds().unwrap();
        assert!(title.x1 <= disconnect.x0 && link.x1 <= disconnect.x0);
        assert!(title.height() <= 26.);
        window.button(&format!("Send to {name}"));
        window.button(if width < 430. {
            "Queue"
        } else {
            "Add to queue"
        });
        window.button("Clear all");
    }
}

#[test]
fn usb_speed_is_visible_after_pairing_in_compact_and_wide_windows() {
    use usb_direct_transfer::Usb3Speed;
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    for width in [352., 640.] {
        window.size.x = width;
        for transport in [
            Transport::Usb2,
            Transport::Usb3(Usb3Speed::Gbps5),
            Transport::Usb3(Usb3Speed::Gbps10),
            Transport::Usb3(Usb3Speed::Gbps20),
        ] {
            window.app.active_transport = Some(transport);
            let disconnect = window.button("Disconnect").1.bounds().unwrap();
            let status = window
                .draw(vec![])
                .nodes
                .into_iter()
                .find(|(_, node)| {
                    node.label()
                        .into_iter()
                        .chain(node.value())
                        .any(|text| text.contains(transport.label()))
                })
                .unwrap_or_else(|| panic!("missing {} at {width}", transport.label()))
                .1;
            let bounds = status.bounds().unwrap();
            assert!(bounds.x0 >= 0. && bounds.x1 <= disconnect.x0);
        }
    }
}

#[test]
fn blocked_usb_shows_cable_help_instead_of_connect() {
    let mut window = Window::new();
    window.size /= 1.25;
    let mut report = ConnectionReport::default();
    report.detected_usb = Some(Transport::Usb2);
    report.usb_block = Some("USB overcurrent recorded".into());
    window.app.connection = Some(Arc::new(report));
    let controls = window.draw(vec![]);
    assert!(
        !controls
            .nodes
            .iter()
            .any(|(_, node)| node.role() == Role::Button && node.label() == Some("Connect"))
    );
    window.click("Cable help");
    assert!(matches!(window.app.detail, Some(view::Detail::Connection)));
    assert!(window.app.session.is_none());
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
        window.button("Save to /tmp/Downloads");
        window.app.incoming = Some(incoming(vec!["Trip.jpg".into()], 1024));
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

fn visible<'a>(tree: &'a TreeUpdate, text: &str) -> &'a Node {
    tree.nodes
        .iter()
        .map(|(_, node)| node)
        .find(|node| {
            node.label()
                .into_iter()
                .chain(node.value())
                .any(|s| s.contains(text))
        })
        .unwrap_or_else(|| {
            panic!(
                "Missing {text:?} in {:?}",
                tree.nodes
                    .iter()
                    .flat_map(|(_, node)| node.label().into_iter().chain(node.value()))
                    .collect::<Vec<_>>()
            )
        })
}

fn hidden(tree: &TreeUpdate, text: &str) {
    for (_, node) in &tree.nodes {
        for label in node.label().into_iter().chain(node.value()) {
            assert!(!label.contains(text), "unexpected {text:?} in {label:?}");
        }
    }
}

#[test]
fn transfer_starts_with_one_bar_and_expands_to_show_the_recorded_speed() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.active_transport = Some(Transport::Thunderbolt);
    window.app.receiving = true;
    window.app.active_batch = Some(TransferInfo {
        peer_name: OTHER_COMPUTER.into(),
        items: vec![TransferItem {
            name: "Trip".into(),
            parent: Some("~/A".into()),
            size: Some(ItemSize::Folder {
                files: 2,
                bytes: 8 << 20,
            }),
        }],
        bytes: 8 << 20,
        destination: Some("/inbox".into()),
        metrics: None,
    });
    let now = Instant::now();
    let mut progress = Progress::new(true, None, now - Duration::from_secs(2), 0, 8 << 20);
    progress.sample(now - Duration::from_secs(1), 3 << 20, 8 << 20, None);
    progress.sample(
        now,
        4 << 20,
        8 << 20,
        Some(FileProgress {
            root: 0,
            path: "Trip/a.mov".into(),
            number: 1,
            count: 2,
            done: 4 << 20,
            total: 6 << 20,
        }),
    );
    window.app.progress = Some(progress);
    for size in [DEFAULT_SIZE, MIN_SIZE, MIN_SIZE / 1.25] {
        window.size = size;
        let cancel = window.button("Cancel transfer").1.bounds().unwrap();
        assert_eq!(window.button("More details").1.is_expanded(), Some(false));
        let tree = window.draw(vec![]);
        let progress = visible(&tree, "Overall progress");
        assert_eq!(progress.role(), Role::ProgressIndicator);
        assert_eq!(progress.numeric_value(), Some(50.));
        let bar = progress.bounds().unwrap();
        assert_eq!(bar.x1, cancel.x1);
        assert_eq!(
            bar.x0,
            visible(&tree, "4.0 MiB of 8.0 MiB").bounds().unwrap().x0
        );
        assert!(visible(&tree, "50.0%").bounds().unwrap().y1 <= bar.y0);
        visible(&tree, "a.mov");
        visible(&tree, "4s left");
        for message in [
            "Transfer speed history",
            "MiB/s",
            "elapsed",
            "~/A/",
            "/inbox",
            "Queue",
        ] {
            hidden(&tree, message);
        }
        window.click("More details");
        assert_eq!(window.size.x, size.x);
        assert!(window.size.y > size.y);
        assert_eq!(window.button("Fewer details").1.is_expanded(), Some(true));
        window.button("Cancel transfer");
        let tree = window.draw(vec![]);
        let graph = visible(&tree, "Transfer speed history").bounds().unwrap();
        assert_eq!((graph.x0, graph.x1), (bar.x0, bar.x1));
        assert!(graph.height() >= 90.);
        for message in [
            "From",
            "To",
            "~/A/Trip/a.mov",
            "/inbox",
            "1.0 MiB/s",
            "2.0 MiB/s",
            "Transfer speed history",
        ] {
            let bounds = visible(&tree, message).bounds().unwrap();
            assert!(
                bounds.x0 >= 0.
                    && bounds.x1 <= f64::from(window.size.x)
                    && bounds.y0 >= 0.
                    && bounds.y1 <= f64::from(window.size.y),
                "{message} outside {size:?}"
            );
        }
        if size.y >= MIN_SIZE.y {
            visible(&tree, "3.0 MiB/s");
        }
        window.click("Fewer details");
        assert!((window.size - size).length() < 0.5);
        hidden(&window.draw(vec![]), "Transfer speed history");
    }
    window.size = DEFAULT_SIZE;
    window.click("More details");
    window.app.destination = Some("/inbox".into());
    window.app.progress.as_mut().unwrap().sample(
        now + Duration::from_secs(2),
        8 << 20,
        8 << 20,
        None,
    );
    window
        .app
        .complete_transfer(&window.ctx, true, Summary::default());
    window.draw(vec![]);
    assert_eq!(window.size, DEFAULT_SIZE);
    window.click("Details");
    window.button("Done");
    let tree = window.draw(vec![]);
    for message in [
        "~/A/Trip",
        "2 files",
        "8.0 MiB",
        "/inbox",
        "Avg 2.0 MiB/s",
        "Peak 3.0 MiB/s",
    ] {
        visible(&tree, message);
    }
}

#[test]
fn single_file_shows_totals_once_and_only_offers_a_nonempty_queue() {
    let mut window = Window::new();
    window.size = DEFAULT_SIZE;
    window.app.pairing = Pairing::Paired;
    window
        .app
        .add_paths(vec!["clip.mov".into()], SourceKind::File);
    window.click(&format!("Send to {OTHER_COMPUTER}"));
    window.expect_send(&["clip.mov"]);
    window.app.progress = Some(Progress::new(
        false,
        Some(FileProgress {
            root: 0,
            path: "clip.mov".into(),
            number: 1,
            count: 1,
            done: 355,
            total: 1000,
        }),
        Instant::now(),
        355,
        1000,
    ));
    let tree = window.draw(vec![]);
    visible(&tree, "Sending");
    visible(&tree, "clip.mov");
    visible(&tree, "35.5%");
    let totals = tree
        .nodes
        .iter()
        .filter(|(_, node)| node.role() == Role::Label && node.value() == Some("355 B of 1000 B"));
    assert_eq!(totals.count(), 1);
    for message in [
        "1 / 1",
        "File 1 of 1",
        "Folder not shared",
        "Queue",
        "Transfer speed history",
    ] {
        hidden(&tree, message);
    }
    window.click("More details");
    window
        .app
        .add_paths(vec!["later.txt".into()], SourceKind::File);
    window.click("Back to transfer");
    window.button("Fewer details");
    window.click("Queue");
    window.button("Remove later.txt");
}

#[test]
fn transfer_details_respect_manual_resizes_and_reset_for_each_transfer() {
    let mut window = Window::new();
    window.app.pairing = Pairing::Paired;
    window.app.receiving = true;
    let new_progress = || Progress::new(true, None, Instant::now(), 0, 1000);
    window.app.progress = Some(new_progress());
    window.click("More details");
    let large = window.size + egui::vec2(40., 60.);
    window.size = large;
    window.click("Fewer details");
    assert_eq!(window.size, large);
    window.click("More details");
    assert_eq!(window.size, large);
    window.size = MIN_SIZE / 1.25;
    window.button("Fewer details");
    window.button("Cancel transfer");
    let tree = window.draw(vec![]);
    visible(&tree, "Transfer speed history");
    hidden(&tree, "MiB/s");
    window.app.progress = Some(new_progress());
    window.button("More details");
    hidden(&window.draw(vec![]), "Transfer speed history");
}

#[test]
fn selection_lists_per_folder_and_combined_sizes_as_previews_arrive() {
    let mut window = Window::new();
    window.size = DEFAULT_SIZE;
    let first = Arc::new(SelectionPreview::default());
    let second = Arc::new(SelectionPreview::default());
    for (name, slot) in [("/one/Trip", &first), ("/two/Photos", &second)] {
        window.app.queued.insert(
            name.into(),
            QueuedItem {
                kind: SourceKind::Folder,
                preview: Arc::clone(slot),
                show_parent: false,
            },
        );
    }
    visible(&window.draw(vec![]), "Calculating…");
    first
        .size
        .set(Some(ItemSize::Folder {
            files: 2,
            bytes: 3 << 20,
        }))
        .unwrap();
    second
        .size
        .set(Some(ItemSize::Folder {
            files: 5,
            bytes: 4 << 20,
        }))
        .unwrap();
    let tree = window.draw(vec![]);
    for message in [
        "/one/Trip",
        "2 files",
        "3.0 MiB",
        "/two/Photos",
        "5 files",
        "4.0 MiB",
        "7.0 MiB",
    ] {
        visible(&tree, message);
    }
    window.click("Remove Trip");
    let tree = window.draw(vec![]);
    visible(&tree, "From");
    visible(&tree, "To");
    visible(&tree, "/two/Photos");
    visible(&tree, "4.0 MiB");
}
