#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use indexmap::IndexMap;
use usb_direct_transfer::{
    ConnectionMonitor, ConnectionReport, Event, FileProgress, ItemSize, LinkStatus, Options,
    PairingStore, Pending, PreparationProgress, SelectedSource, Session, SessionError,
    SourceInspector, Summary, TransferItem, Transport, discard, pending, probe_peer, start_desktop,
};

#[path = "usb-transfer-gui/appearance.rs"]
mod appearance;
#[path = "usb-transfer-gui/picker.rs"]
mod picker;
#[path = "usb-transfer-gui/progress.rs"]
mod progress;
#[path = "usb-transfer-gui/queue.rs"]
mod queue;
#[path = "usb-transfer-gui/speed.rs"]
mod speed;
#[cfg(test)]
#[path = "usb-transfer-gui/ui_tests.rs"]
mod ui_tests;
#[path = "usb-transfer-gui/view.rs"]
mod view;

use picker::{NativePicker, Pick, Selection, SourceKind};
use queue::{Batch, SendQueue};

type Command = usb_direct_transfer::Command<SelectedSource>;

const TITLE: &str = "USB Direct Transfer";
const APP_ID: &str = PairingStore::APP_ID;
const OTHER_COMPUTER: &str = if cfg!(target_os = "linux") {
    "Mac"
} else if cfg!(target_os = "macos") {
    "Ubuntu"
} else {
    "the other computer"
};
const DESTINATION_KEY: &str = "destination";
const COMPACT_LAYOUT_KEY: &str = "compact_layout";
const DEFAULT_SIZE: egui::Vec2 = egui::vec2(680., 204.);
const MIN_SIZE: egui::Vec2 = egui::vec2(440., 196.);
const RATE_STALE_AFTER: Duration = Duration::from_secs(3);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id(APP_ID)
            .with_icon(appearance::app_icon())
            .with_decorations(true)
            .with_inner_size(DEFAULT_SIZE)
            .with_min_inner_size(MIN_SIZE)
            .with_drag_and_drop(true),
        #[cfg(target_os = "linux")]
        event_loop_builder: gnome_window_manager(),
        ..Default::default()
    };
    eframe::run_native(
        TITLE,
        options,
        Box::new(|context| Ok(Box::new(Desktop::new(context)))),
    )
}

#[cfg(target_os = "linux")]
fn gnome_window_manager() -> Option<eframe::EventLoopBuilderHook> {
    use winit::platform::x11::EventLoopBuilderExtX11;

    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok()?;
    if std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland")
        || !desktop
            .split(':')
            .any(|part| part.eq_ignore_ascii_case("GNOME"))
    {
        return None;
    }

    // GNOME Wayland uses client-drawn decorations for this window. With
    // XWayland, the window manager draws the desktop's configured title bar.
    let display = std::env::var("DISPLAY").ok()?;
    if !display.starts_with(':') {
        return None;
    }
    x11rb::connect(Some(&display)).ok()?;
    Some(Box::new(|builder| {
        builder.with_x11();
    }))
}

struct Repaint(egui::Context);

impl Wake for Repaint {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.request_repaint();
    }
}

enum Background {
    PeerCheck(Result<(), String>),
    Pending(PathBuf, Result<Vec<Pending>, String>),
    Discarded(PathBuf, Result<(), String>),
    FolderOpened(Result<(), String>),
}

struct LiveConnection {
    updates: Receiver<Arc<ConnectionReport>>,
    stop: Arc<AtomicBool>,
}

impl LiveConnection {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, updates) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut monitor = ConnectionMonitor::default();
            let mut last_report = None;
            while !cancelled.load(Ordering::Relaxed) {
                let report = monitor.poll();
                if last_report.as_deref() != Some(&report) {
                    let report = Arc::new(report);
                    match tx.try_send(Arc::clone(&report)) {
                        Ok(()) => {
                            last_report = Some(report);
                            ctx.request_repaint();
                        }
                        Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    }
                }
                for _ in 0..10 {
                    if cancelled.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        });
        Self { updates, stop }
    }
}

impl Drop for LiveConnection {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct TransferInfo {
    // A receipt can outlive the connection it came from.
    peer_name: String,
    items: Vec<TransferItem>,
    bytes: u64,
    // This label is for display only. Opening a folder always uses the local
    // path recorded on the receipt.
    destination: Option<String>,
    metrics: Option<speed::Finished>,
}

/// Each selection owns its preview. Dropping it also cancels a folder scan.
struct QueuedItem {
    kind: SourceKind,
    preview: Arc<SelectionPreview>,
    show_parent: bool,
}

#[derive(Default)]
struct SelectionPreview {
    source: OnceLock<SelectedSource>,
    size: OnceLock<Option<ItemSize>>,
}

impl SelectionPreview {
    // The preview worker normally captures this. An immediate click on
    // Queue pins any remaining top-level items before the batch can wait.
    fn source(&self, path: &Path) -> &SelectedSource {
        self.source
            .get_or_init(|| SelectedSource::new(path.to_owned()))
    }
}

struct Progress {
    receiving: bool,
    file: Option<FileProgress>,
    sampled_at: Instant,
    history: speed::History,
    details_open: bool,
    done: u64,
    total: u64,
}

impl Progress {
    fn new(
        receiving: bool,
        file: Option<FileProgress>,
        at: Instant,
        done: u64,
        total: u64,
    ) -> Self {
        Self {
            receiving,
            file,
            sampled_at: at,
            history: speed::History::new(at, done),
            details_open: false,
            done,
            total,
        }
    }

    fn sample(&mut self, at: Instant, done: u64, total: u64, file: Option<FileProgress>) {
        self.history.record(at, done);
        self.file = file;
        self.sampled_at = at;
        self.done = done;
        self.total = total;
    }

    fn rate(&self, now: Instant) -> Option<f64> {
        self.history.current(now)
    }
}

enum TransferResult {
    Completed {
        saved_to: Option<PathBuf>,
        summary: Summary,
        batches: Vec<TransferInfo>,
    },
    Canceled,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Page {
    Transfers,
    Settings,
}

enum Pairing {
    Idle,
    Preparing(LinkStatus),
    PortBusy,
    Searching(Instant),
    Compare(String),
    WaitingForConfirmation,
    Paired,
    Disconnecting,
}

/// Auto-connect at most once per attachment. An approval refusal, Cancel or
/// Disconnect must leave the app idle until the user acts or changes cables.
#[derive(Default)]
struct Reconnect {
    last: Option<String>,
}

impl Reconnect {
    fn observe(&mut self, attachment: Option<String>, enabled: bool, idle: bool) -> bool {
        if self.last == attachment {
            return false;
        }
        self.last = attachment;
        self.last.is_some() && enabled && idle
    }
}

struct Desktop {
    session: Option<Session>,
    pairing: Pairing,
    store: Option<PairingStore>,
    storage_error: Option<String>,
    remembered: bool,
    reconnect: Reconnect,
    remember_choice: Option<bool>,
    replacing: bool,
    page: Page,
    interface_text: String,
    peer_text: String,
    session_detail: Option<String>,
    active_transport: Option<Transport>,
    peer_name: Option<String>,
    error: Option<SessionError>,
    destination: Option<PathBuf>,
    // Picker and drop results stay separate from the batches approved to send.
    queued: Batch,
    queue: SendQueue,
    offered: Batch,
    incoming: Option<TransferInfo>,
    active_batch: Option<TransferInfo>,
    awaiting_approval: bool,
    receiving: bool,
    preparation: Option<PreparationProgress>,
    download_preparation: Option<PreparationProgress>,
    progress: Option<Progress>,
    // Restore the window after the expanded transfer finishes or is closed.
    collapsed_height: Option<f32>,
    result: Option<TransferResult>,
    saved: Vec<Pending>,
    confirm_discard: Option<String>,
    loading_pending: bool,
    discarding: bool,
    peer_check: Option<Result<(), String>>,
    checking_peer: bool,
    connection: Option<Arc<ConnectionReport>>,
    connection_watch: LiveConnection,
    detail: Option<view::Detail>,
    diagnostics_tab: view::DiagnosticsTab,
    picker: NativePicker,
    background_tx: Sender<Background>,
    background_rx: Receiver<Background>,
    repaint: Waker,
}

impl Desktop {
    fn new(context: &eframe::CreationContext<'_>) -> Self {
        let store = eframe::storage_dir(APP_ID)
            .filter(|dir| cfg!(unix) && dir.is_absolute())
            .map(PairingStore::new);
        let destination = context
            .storage
            .and_then(|storage| storage.get_string(DESTINATION_KEY))
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::home_dir()
                    .map(|home| home.join("Downloads"))
                    .filter(|p| p.is_dir())
            });
        let ctx = &context.egui_ctx;
        // eframe restores the previous window before creating the app. Migrate
        // the old tall layout once, then respect subsequent manual resizes.
        if let Some(storage) = context.storage
            && storage.get_string(COMPACT_LAYOUT_KEY).is_none()
            && storage.get_string(DESTINATION_KEY).is_some()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(DEFAULT_SIZE));
        }
        Self::init(ctx, store, destination, LiveConnection::new(ctx))
    }

    fn init(
        ctx: &egui::Context,
        store: Option<PairingStore>,
        destination: Option<PathBuf>,
        connection_watch: LiveConnection,
    ) -> Self {
        let (background_tx, background_rx) = mpsc::channel();
        let (remembered, storage_error) = match store.as_ref().map(PairingStore::remembered) {
            Some(Ok(remembered)) => (remembered, None),
            Some(Err(error)) => (
                false,
                Some(format!("Could not read the saved pairing. {error}")),
            ),
            None => (false, None),
        };
        appearance::configure(ctx);
        let mut app = Self {
            session: None,
            pairing: Pairing::Idle,
            store,
            storage_error,
            remembered,
            reconnect: Reconnect::default(),
            remember_choice: None,
            replacing: false,
            page: Page::Transfers,
            interface_text: String::new(),
            peer_text: String::new(),
            session_detail: None,
            active_transport: None,
            peer_name: None,
            error: None,
            destination,
            queued: IndexMap::new(),
            queue: SendQueue::default(),
            offered: IndexMap::new(),
            incoming: None,
            active_batch: None,
            awaiting_approval: false,
            receiving: false,
            preparation: None,
            download_preparation: None,
            progress: None,
            collapsed_height: None,
            result: None,
            saved: Vec::new(),
            confirm_discard: None,
            loading_pending: false,
            discarding: false,
            peer_check: None,
            checking_peer: false,
            connection: None,
            connection_watch,
            detail: None,
            diagnostics_tab: view::DiagnosticsTab::Overview,
            picker: NativePicker::default(),
            background_tx,
            background_rx,
            repaint: Waker::from(Arc::new(Repaint(ctx.clone()))),
        };
        app.refresh_pending(ctx);
        app
    }

    fn options(&self) -> Options {
        Options {
            interface: nonempty(&self.interface_text),
            peer: nonempty(&self.peer_text),
        }
    }

    fn peer_label(&self) -> &str {
        self.peer_name.as_deref().unwrap_or(OTHER_COMPUTER)
    }

    fn background(&self, ctx: &egui::Context, job: impl FnOnce() -> Background + Send + 'static) {
        let tx = self.background_tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = tx.send(job());
            ctx.request_repaint();
        });
    }

    fn check_peer(&mut self, ctx: &egui::Context) {
        let options = self.options();
        self.checking_peer = true;
        self.peer_check = None;
        self.background(ctx, move || {
            Background::PeerCheck(probe_peer(&options).map_err(|error| format!("{error:#}")))
        });
    }

    fn refresh_pending(&mut self, ctx: &egui::Context) {
        let Some(destination) = self.destination.clone() else {
            return;
        };
        self.confirm_discard = None;
        self.loading_pending = true;
        self.background(ctx, move || {
            let result = pending(&destination).map_err(|error| format!("{error:#}"));
            Background::Pending(destination, result)
        });
    }

    fn discard(&mut self, ctx: &egui::Context, id: String) {
        let Some(destination) = self.destination.clone() else {
            return;
        };
        self.discarding = true;
        self.background(ctx, move || {
            let result = discard(&destination, &id).map_err(|error| format!("{error:#}"));
            Background::Discarded(destination, result)
        });
    }

    fn update_background(&mut self, ctx: &egui::Context) {
        while let Ok(report) = self.connection_watch.updates.try_recv() {
            let automatic =
                self.store.is_some() && self.storage_error.is_none() && self.options().automatic();
            let connect =
                self.reconnect
                    .observe(report.attachment(), automatic, self.session.is_none());
            self.connection = Some(report);
            if connect {
                self.begin();
            }
        }
        while let Ok(message) = self.background_rx.try_recv() {
            match message {
                Background::PeerCheck(result) => {
                    self.checking_peer = false;
                    self.peer_check = Some(result);
                }
                Background::Pending(path, result) if Some(&path) == self.destination.as_ref() => {
                    self.loading_pending = false;
                    match result {
                        Ok(items) => self.saved = items,
                        Err(error) => self.error = Some(SessionError::Other(error)),
                    }
                }
                Background::Discarded(path, result) => {
                    self.discarding = false;
                    if let Err(error) = result {
                        self.error = Some(SessionError::Other(error));
                    }
                    if Some(&path) == self.destination.as_ref() {
                        self.refresh_pending(ctx);
                    }
                }
                Background::FolderOpened(Err(message)) => {
                    self.error = Some(SessionError::Other(message))
                }
                Background::FolderOpened(Ok(())) | Background::Pending(_, _) => {}
            }
        }
    }

    fn open_received_folder(&self, ctx: &egui::Context) {
        let Some(TransferResult::Completed {
            saved_to: Some(folder),
            ..
        }) = &self.result
        else {
            return;
        };
        // Use the actual destination from this transfer, even if Settings changed.
        let folder = folder.clone();
        self.background(ctx, move || {
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else if cfg!(windows) {
                "explorer"
            } else {
                "xdg-open"
            };
            let opened = folder.is_absolute()
                && folder.is_dir()
                && std::process::Command::new(opener)
                    .arg(&folder)
                    .status()
                    .is_ok_and(|status| status.success());
            Background::FolderOpened(if opened {
                Ok(())
            } else {
                Err(format!(
                    "Could not open the save folder at {}.",
                    folder.display()
                ))
            })
        });
    }

    fn open_picker(&mut self, frame: &eframe::Frame, kind: Pick) {
        self.picker.open(
            frame,
            kind,
            self.destination.as_deref(),
            self.peer_name.as_deref().unwrap_or(OTHER_COMPUTER),
        );
        // Start polling even when the rest of the UI is idle.
        self.repaint.wake_by_ref();
    }

    fn update_picker(&mut self, ctx: &egui::Context) {
        match self.picker.poll(&self.repaint) {
            Some(Selection::Sources(paths, kind)) => self.add_paths(paths, kind),
            Some(Selection::Destination(path)) => {
                self.destination = Some(path);
                self.saved.clear();
                self.confirm_discard = None;
                self.refresh_pending(ctx);
            }
            None => {}
        }
    }

    fn forget_computer(&mut self) {
        if self.session.is_some() {
            return;
        }
        if let Some(store) = &self.store {
            if let Err(error) = store.forget() {
                self.storage_error = Some(format!("Could not forget this computer. {error}"));
                return;
            }
            self.storage_error = None;
            self.remembered = false;
            self.detail = None;
        }
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>, kind: SourceKind) {
        // Drops and native selections only stage items. A different connection or
        // an incoming offer may have arrived while the dialog was open.
        let first_new = self.unsent_count();
        let mut previews = Vec::new();
        for path in paths {
            if let Some(item) = self.queued.get_mut(&path) {
                if kind != SourceKind::Unspecified {
                    item.kind = kind;
                }
                continue;
            }
            let preview = Arc::new(SelectionPreview::default());
            previews.push((path.clone(), Arc::downgrade(&preview)));
            self.queued.insert(
                path,
                QueuedItem {
                    kind,
                    preview,
                    show_parent: false,
                },
            );
        }
        if !previews.is_empty() && !self.queue.waiting.is_empty() {
            self.queue.reveal = Some(first_new);
        }
        self.mark_duplicate_names();
        if self.incoming.is_none() && self.detail.is_none() && !self.busy() {
            self.result = None;
        }
        if !previews.is_empty() {
            let repaint = self.repaint.clone();
            let store = self.store.clone();
            thread::spawn(move || {
                let mut inspector = SourceInspector::new(store.as_ref()).ok();
                for (i, (path, slot)) in previews.into_iter().enumerate() {
                    // A removed and re-added path gets an independent preview.
                    let Some(source) = slot.upgrade().map(|p| p.source(&path).clone()) else {
                        continue;
                    };
                    let preview = inspector.as_mut().and_then(|inspector| {
                        inspector.preview(&source, || slot.strong_count() == 0).ok()
                    });
                    if let Some(slot) = slot.upgrade() {
                        let _ = slot.size.set(preview);
                        if i % 64 == 0 || matches!(preview, Some(ItemSize::Folder { .. })) {
                            repaint.wake_by_ref();
                        }
                    }
                }
                repaint.wake_by_ref();
            });
        }
        if self.incoming.is_none() {
            self.page = Page::Transfers;
            self.queue.open = self.busy();
        }
    }

    fn mark_duplicate_names(&mut self) {
        use std::collections::hash_map::Entry;
        let mut names: HashMap<_, &mut bool> = HashMap::new();
        for (path, item) in self
            .queue
            .waiting
            .iter_mut()
            .chain([&mut self.queued])
            .flatten()
        {
            item.show_parent = false;
            match names.entry(path.file_name()) {
                Entry::Vacant(slot) => {
                    slot.insert(&mut item.show_parent);
                }
                Entry::Occupied(mut first) => {
                    **first.get_mut() = true;
                    item.show_parent = true;
                }
            }
        }
    }

    fn send_command(&mut self, command: Command) -> bool {
        let sent = self
            .session
            .as_ref()
            .is_some_and(|session| session.commands.send_selected(command).is_ok());
        if !sent {
            self.error = Some(SessionError::Other(
                "The session ended. Reconnect to continue.".into(),
            ));
        }
        sent
    }

    fn begin(&mut self) {
        let repaint = self.repaint.clone();
        self.session = Some(start_desktop(
            self.options(),
            self.destination.clone().unwrap_or_default(),
            self.store.clone().filter(|_| self.storage_error.is_none()),
            move || repaint.wake_by_ref(),
        ));
        self.error = None;
        self.session_detail = None;
        self.active_transport = None;
        self.peer_name = None;
        self.pairing = Pairing::Preparing(LinkStatus::Waiting);
    }

    fn disconnect(&mut self, ctx: &egui::Context) {
        self.session.take();
        self.pairing = Pairing::Idle;
        self.remember_choice = None;
        self.active_transport = None;
        self.peer_name = None;
        self.incoming = None;
        self.restore_selection();
        self.receiving = false;
        self.awaiting_approval = false;
        self.preparation = None;
        self.download_preparation = None;
        self.progress = None;
        self.active_batch = None;
        self.refresh_pending(ctx);
    }

    fn request_disconnect(&mut self) {
        if let Some(session) = &self.session {
            self.queue.running = false;
            session.disconnect();
            self.pairing = Pairing::Disconnecting;
        }
    }

    fn cancel_transfer(&mut self) {
        if let Some(session) = &self.session {
            self.queue.running = false;
            session.cancel_transfer();
            self.result = Some(TransferResult::Canceled);
            self.pairing = Pairing::Disconnecting;
        }
    }

    fn compare(&mut self, code: String, remember: Option<bool>, replacing: bool) {
        if matches!(self.pairing, Pairing::Disconnecting) {
            return;
        }
        self.remember_choice = remember;
        self.replacing = replacing;
        self.pairing = Pairing::Compare(code);
        self.detail = None;
        self.page = Page::Transfers;
    }

    fn confirm_pairing(&mut self, matching: bool) {
        let command = if matching && self.remember_choice == Some(true) {
            Command::ConfirmAndRemember
        } else {
            Command::Confirm(matching)
        };
        if self.send_command(command) {
            self.pairing = if matching {
                Pairing::WaitingForConfirmation
            } else {
                Pairing::Disconnecting
            };
        }
    }

    fn sending(&self) -> bool {
        !self.offered.is_empty()
    }

    fn session_error(&mut self, error: SessionError) {
        // Unplugging an idle cable can surface as a socket error on either
        // end. Keep the technical detail in diagnostics and let the header
        // show the new connection state without obscuring a completed transfer.
        if let SessionError::ConnectionLost(detail) = error {
            self.session_detail = Some(detail);
            let message = if self.sending() {
                Some("Transfer interrupted. Reconnect and send the selection again.")
            } else if self.receiving || self.incoming.is_some() {
                // The offer may have ended before Accept or Decline cleared
                // the receipt from the previous transfer.
                self.result = None;
                Some("Transfer interrupted. Reconnect and ask the sender to try again.")
            } else if matches!(self.pairing, Pairing::Paired | Pairing::Disconnecting) {
                None
            } else {
                Some("Connection lost. Reconnect the cable and keep both apps open.")
            };
            if let Some(message) = message {
                self.error = Some(SessionError::Other(message.into()));
            }
        } else {
            self.error = Some(error);
        }
        if self.incoming.is_none() && !(self.receiving && self.sending()) {
            self.restore_selection();
            self.preparation = None;
            self.awaiting_approval = false;
        } else if self.incoming.is_none() {
            // A local send is already in the session behind this failed
            // receive. Its own outcome will decide whether to restore it.
            self.queue.running = false;
        }
        self.receiving = false;
        self.download_preparation = None;
        self.progress = None;
        self.active_batch = None;
    }

    fn respond_to_transfer(&mut self, accept: bool) {
        let destination = if accept {
            let Some(folder) = self.destination.clone() else {
                return;
            };
            Some(folder)
        } else {
            None
        };
        if self.send_command(Command::Approve(destination)) {
            self.error = None;
            self.result = None;
            self.receiving = true;
        }
    }

    fn update_session(&mut self, ctx: &egui::Context) {
        for _ in 0..512 {
            let Some(session) = self.session.as_ref() else {
                return;
            };
            let event = match session.events.try_recv() {
                Ok(event) => event,
                Err(mpsc::TryRecvError::Empty) => {
                    // Drain incoming offers and disconnections before starting
                    // another batch, even when events arrive in the same frame.
                    self.advance_queue();
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.disconnect(ctx);
                    return;
                }
            };
            match event {
                Event::Link(link) => {
                    if !matches!(self.pairing, Pairing::Disconnecting) {
                        self.session_detail = Some(link.to_string());
                        if let LinkStatus::Using(transport, _) = link {
                            self.active_transport = Some(transport);
                            self.pairing = Pairing::Searching(Instant::now());
                        } else {
                            self.pairing = Pairing::Preparing(link);
                        }
                    }
                }
                Event::Status(status) => {
                    self.session_detail = Some(status);
                    if matches!(self.pairing, Pairing::PortBusy) {
                        self.pairing = Pairing::Searching(Instant::now());
                    }
                }
                Event::PairingPortBusy(status) => {
                    self.session_detail = Some(status);
                    if matches!(self.pairing, Pairing::Searching(_)) {
                        self.pairing = Pairing::PortBusy;
                    }
                }
                Event::PairCode(code) => self.compare(code, None, false),
                Event::PairDevice { code, replacing } => {
                    self.compare(code, Some(!replacing), replacing)
                }
                Event::Remembered => self.remembered = true,
                Event::Paired { peer_name } => {
                    if !matches!(self.pairing, Pairing::Disconnecting) {
                        self.peer_name = peer_name;
                        self.pairing = Pairing::Paired;
                    }
                }
                Event::AwaitingApproval(waiting) => self.awaiting_approval = waiting,
                Event::Incoming { items, bytes } => {
                    self.incoming = Some(TransferInfo {
                        peer_name: self.peer_label().to_owned(),
                        items,
                        bytes,
                        destination: None,
                        metrics: None,
                    });
                    self.queue.open = false;
                    self.detail = None;
                    self.page = Page::Transfers;
                }
                Event::Sending {
                    items,
                    bytes,
                    destination,
                } => {
                    self.active_batch = Some(TransferInfo {
                        peer_name: self.peer_label().to_owned(),
                        items,
                        bytes,
                        destination,
                        metrics: None,
                    });
                }
                Event::IncomingClosed { accepted } => {
                    let incoming = self.incoming.take();
                    if accepted {
                        self.active_batch = incoming.map(|mut batch| {
                            batch.destination = self
                                .destination
                                .as_deref()
                                .map(usb_direct_transfer::display_path);
                            batch
                        });
                    }
                    self.receiving = accepted;
                    self.download_preparation = None;
                }
                Event::Preparing {
                    receiving,
                    progress,
                } => {
                    if receiving && self.receiving {
                        self.download_preparation = Some(progress);
                    } else if !receiving && self.sending() {
                        self.preparation = Some(progress);
                    }
                }
                Event::Progress {
                    receiving,
                    done,
                    total,
                    file,
                    sampled_at,
                } => match &mut self.progress {
                    Some(progress) if progress.receiving == receiving => {
                        progress.sample(sampled_at, done, total, file);
                    }
                    _ => {
                        self.progress =
                            Some(Progress::new(receiving, file, sampled_at, done, total));
                    }
                },
                Event::Completed { receiving, summary } => {
                    self.complete_transfer(ctx, receiving, summary);
                }
                Event::Error(error) => self.session_error(error),
                Event::Disconnected => self.disconnect(ctx),
            }
        }
        ctx.request_repaint();
    }
}

impl eframe::App for Desktop {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Process link loss before a new attachment arriving in the same frame.
        self.update_session(ctx);
        self.update_title(ctx);
        self.update_background(ctx);
        self.update_picker(ctx);
        let dropped: Vec<_> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            self.add_paths(dropped, SourceKind::Unspecified);
        }
        self.draw(ctx, frame);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let destination = self
            .destination
            .as_ref()
            .and_then(|path| path.to_str())
            .unwrap_or_default();
        storage.set_string(DESTINATION_KEY, destination.to_owned());
        storage.set_string(COMPACT_LAYOUT_KEY, "1".into());
    }
}

fn display_name(path: &Path) -> String {
    usb_direct_transfer::display_path(path.file_name().map_or(path, Path::new))
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn size(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_has_one_attempt_per_attachment_and_honors_disconnect() {
        let mut reconnect = Reconnect::default();
        let usb = || Some("usb/3-4:11".to_string());
        assert!(!reconnect.observe(None, true, true));
        assert!(reconnect.observe(usb(), true, true));
        assert!(!reconnect.observe(usb(), true, false));
        assert!(!reconnect.observe(usb(), true, true));
        assert!(!reconnect.observe(None, true, true));
        assert!(reconnect.observe(usb(), true, true));
        assert!(reconnect.observe(Some("usb/3-4:12".into()), true, true));
        assert!(!reconnect.observe(None, true, true));
        assert!(reconnect.observe(Some("thunderbolt/bridge0".into()), true, true));
    }

    #[test]
    fn disabled_or_busy_pairing_does_not_auto_start() {
        let mut reconnect = Reconnect::default();
        let link = || Some("usb/3-4:15".to_string());
        assert!(!reconnect.observe(link(), false, true));
        assert!(!reconnect.observe(link(), true, true));
        assert!(!reconnect.observe(None, true, false));
        assert!(!reconnect.observe(link(), true, false));
        assert!(!reconnect.observe(link(), true, true));
    }

    #[test]
    fn transfer_rate_excludes_resumed_bytes_and_waits_for_a_sample() {
        let started = Instant::now();
        let mut progress = Progress::new(true, None, started, 800, 1000);
        assert_eq!(progress.rate(started), None);
        progress.sample(started + Duration::from_secs(2), 900, 1000, None);
        assert_eq!(progress.rate(progress.sampled_at), Some(50.0));
        assert_eq!(
            progress.rate(progress.sampled_at + Duration::from_secs(4)),
            None
        );
    }
}
