use crate::{
    SelectedSource, SessionError, network,
    pairing::PairingStore,
    stream::{ReadWrite, read_array},
    transfer,
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use transfer::{Destination, Manifest, OfferPreview, Prepared, ResumeVerification, Summary};

mod computer_name;
mod connection;
mod frame;

use connection::{Channel, PeerDetails, Protocol, authorize, secure};
use frame::{Frame, encode_frame, frame_too_large, read_frame, write_frame, write_receipt};

const MIN_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const OFFER_HEARTBEAT: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum Command<T = PathBuf> {
    Confirm(bool),
    ConfirmAndRemember,
    /// Submit one batch. Sends in a paired session are offered in submission
    /// order, with a separate approval and receipt for each batch.
    Send(Vec<T>),
    Approve(Option<PathBuf>),
    Disconnect,
}

impl<T> Command<T> {
    fn map_sources<U>(self, map: impl FnMut(T) -> U) -> Command<U> {
        match self {
            Self::Confirm(value) => Command::Confirm(value),
            Self::ConfirmAndRemember => Command::ConfirmAndRemember,
            Self::Send(items) => Command::Send(items.into_iter().map(map).collect()),
            Self::Approve(to) => Command::Approve(to),
            Self::Disconnect => Command::Disconnect,
        }
    }
}

type Request = Command<SelectedSource>;

/// Capture a send before it can wait behind another batch or an approval.
/// Only metadata enters the queue. File reads stay on the transfer workers.
#[derive(Clone)]
pub struct CommandSender {
    sender: mpsc::Sender<Request>,
    store: Option<PairingStore>,
}

impl CommandSender {
    fn channel(store: Option<&PairingStore>) -> (Self, mpsc::Receiver<Request>) {
        let (sender, receiver) = mpsc::channel();
        (
            Self {
                sender,
                store: store.cloned(),
            },
            receiver,
        )
    }

    pub fn send(&self, command: Command) -> Result<(), mpsc::SendError<Command>> {
        let command = command.map_sources(SelectedSource::new);
        if let Command::Send(items) = &command {
            for item in items {
                item.capture_folder(self.store.as_ref());
            }
        }
        self.send_selected(command)
            .map_err(|error| mpsc::SendError(error.0.map_sources(|item| item.path().to_path_buf())))
    }

    /// The desktop already captured the items while building its previews.
    pub fn send_selected(
        &self,
        command: Command<SelectedSource>,
    ) -> Result<(), mpsc::SendError<Command<SelectedSource>>> {
        self.sender.send(command)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum PreparationProgress {
    Scanning { files: usize, bytes: u64 },
    Checking { done: u64, total: u64 },
    CheckingSaved { done: u64, total: u64 },
}

#[derive(Debug)]
pub enum Event {
    Link(network::LinkStatus),
    Status(String),
    PairingPortBusy(String),
    PairCode(String),
    PairDevice {
        code: String,
        replacing: bool,
    },
    Remembered,
    Paired {
        /// Display only. Pairing and recognition use the TLS identity.
        peer_name: Option<String>,
    },
    AwaitingApproval(bool),
    Incoming {
        items: Vec<transfer::TransferItem>,
        bytes: u64,
    },
    Sending {
        items: Vec<transfer::TransferItem>,
        bytes: u64,
        destination: Option<String>,
    },
    IncomingClosed {
        accepted: bool,
    },
    Preparing {
        receiving: bool,
        progress: PreparationProgress,
    },
    Progress {
        receiving: bool,
        done: u64,
        total: u64,
        file: Option<transfer::FileProgress>,
        sampled_at: Instant,
    },
    Completed {
        receiving: bool,
        summary: Summary,
    },
    Error(SessionError),
    Disconnected,
}

#[derive(Default)]
struct ConnectionControl {
    cancelled: AtomicBool,
    socket: Mutex<Option<TcpStream>>,
}

impl ConnectionControl {
    fn close(&self, abort_transfer: bool) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(socket) = self.socket.lock().unwrap().take() {
            if abort_transfer {
                // Reset the connection on close so a peer blocked in a write
                // can stop even when its TCP send buffer is full.
                let _ = socket2::SockRef::from(&socket).set_linger(Some(Duration::ZERO));
            }
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    fn attach(&self, stream: &TcpStream) -> Result<()> {
        let mut socket = self.socket.lock().unwrap();
        ensure!(!self.cancelled.load(Ordering::Relaxed), "Session closed");
        *socket = Some(stream.try_clone()?);
        Ok(())
    }
}

pub struct Session {
    pub commands: CommandSender,
    pub events: mpsc::Receiver<Event>,
    control: Arc<ConnectionControl>,
}

impl Session {
    pub fn disconnect(&self) {
        self.control.close(false);
    }

    pub fn cancel_transfer(&self) {
        self.control.close(true);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.disconnect();
    }
}

pub fn start(options: network::Options, destination: PathBuf) -> Session {
    start_with_notify(options, destination, || {})
}

/// Calls `notify` from a worker thread after each event is queued.
pub fn start_with_notify(
    options: network::Options,
    destination: PathBuf,
    notify: impl Fn() + Send + 'static,
) -> Session {
    start_desktop(options, destination, None, notify)
}

/// The GUI can opt in to persistent pairing. The CLI keeps its one-session behavior.
pub fn start_desktop(
    options: network::Options,
    destination: PathBuf,
    store: Option<PairingStore>,
    notify: impl Fn() + Send + 'static,
) -> Session {
    spawn_session(store, notify, move |control, requests, updates, store| {
        let (stream, client, link) = network::connect(&options, &control.cancelled, |status| {
            let event = match status {
                network::ConnectStatus::Link(link) => Event::Link(link),
                network::ConnectStatus::Detail(message) => Event::Status(message),
                network::ConnectStatus::PortBusy(message) => Event::PairingPortBusy(message),
            };
            emit(updates, event);
        })?;
        control.attach(&stream)?;
        link.finish(run(
            (stream, client),
            link.details(),
            &destination,
            requests,
            updates,
            &control.cancelled,
            store.map(|store| (store, options.automatic())),
        ))
    })
}

// All sessions must release the control socket on error so the peer cannot
// stay blocked waiting for a receipt after a failed transfer.
fn spawn_session(
    store: Option<PairingStore>,
    notify: impl Fn() + Send + 'static,
    worker: impl FnOnce(
        &ConnectionControl,
        &mpsc::Receiver<Request>,
        &Updates,
        Option<&PairingStore>,
    ) -> Result<()>
    + Send
    + 'static,
) -> Session {
    let (commands, requests) = CommandSender::channel(store.as_ref());
    let (send, events) = mpsc::channel();
    let updates = Updates {
        send,
        notify: Arc::new(Mutex::new(notify)),
    };
    let control = Arc::new(ConnectionControl::default());
    let worker_control = Arc::clone(&control);
    thread::spawn(move || {
        let result = worker(&worker_control, &requests, &updates, store.as_ref());
        if let Err(error) = result
            && !worker_control.cancelled.load(Ordering::Relaxed)
        {
            emit(&updates, Event::Error(error.into()));
        }
        worker_control.close(false);
        emit(&updates, Event::Disconnected);
    });
    Session {
        commands,
        events,
        control,
    }
}

#[derive(Clone)]
struct Updates {
    send: mpsc::Sender<Event>,
    notify: Arc<Mutex<dyn Fn() + Send>>,
}

fn emit(updates: &Updates, event: Event) {
    if updates.send.send(event).is_ok() {
        (updates.notify.lock().unwrap())();
    }
}

fn progress<'a>(
    updates: &'a Updates,
    receiving: bool,
    manifest: &'a Manifest,
) -> impl FnMut(transfer::CopyProgress) + 'a {
    let mut last = None;
    let mut file_progress = manifest.progress_files();
    move |transfer::CopyProgress { done, total, file }| {
        let now = Instant::now();
        if done == total || last.is_none_or(|at| now - at >= POLL_INTERVAL) {
            emit(
                updates,
                Event::Progress {
                    receiving,
                    done,
                    total,
                    file: file.and_then(&mut file_progress),
                    sampled_at: now,
                },
            );
            last = Some(now);
        }
    }
}

fn preparation_progress(
    updates: &Updates,
    receiving: bool,
) -> impl FnMut(PreparationProgress) + Send + '_ {
    let mut last = None;
    move |progress| {
        use std::mem::discriminant;

        let now = Instant::now();
        let milestone = matches!(progress, PreparationProgress::Scanning { files: 1, .. })
            || matches!(
                progress,
                PreparationProgress::Checking { done, total }
                | PreparationProgress::CheckingSaved { done, total } if done == total
            );
        if milestone
            || last.is_none_or(|(at, previous)| {
                discriminant(&previous) != discriminant(&progress) || now - at >= POLL_INTERVAL
            })
        {
            emit(
                updates,
                Event::Preparing {
                    receiving,
                    progress,
                },
            );
            last = Some((now, progress));
        }
    }
}

fn resume_verification(
    updates: &Updates,
    protocol: Protocol,
    receiving: bool,
) -> ResumeVerification<impl FnMut(u64, u64) + Send + '_> {
    let mut report = preparation_progress(updates, receiving);
    ResumeVerification {
        parallel: protocol == Protocol::ParallelResume,
        checked: move |done, total| report(PreparationProgress::CheckingSaved { done, total }),
    }
}

fn outgoing(
    stream: &mut impl ReadWrite,
    offer: OutgoingOffer,
    updates: &Updates,
    protocol: Protocol,
) -> Result<()> {
    let (frame, mut ready, preparation) = match offer {
        OutgoingOffer::Ready(mut offer) => (std::mem::take(&mut offer.frame), Some(offer), None),
        OutgoingOffer::Preview { frame, preparation } => (frame, None, Some(preparation)),
    };
    stream.write_all(&frame)?;
    stream.flush()?;
    drop(frame);
    emit(updates, Event::AwaitingApproval(true));
    let mut destination = None;
    let acceptance: Frame = loop {
        match read_frame(stream)? {
            Frame::SaveFolder(folder)
                if destination.is_none()
                    && folder.len() <= transfer::MAX_FOLDER_LABEL
                    && ready
                        .as_ref()
                        .is_some_and(|offer| !offer.batch.manifest.source_folders.is_empty()) =>
            {
                destination = Some(transfer::display_name(&folder));
            }
            Frame::Accept => break Frame::Accept,
            Frame::AcceptReuse1M
                if protocol == Protocol::ParallelResume
                    && ready
                        .as_ref()
                        .is_some_and(|offer| offer.batch.manifest.reuse_1m) =>
            {
                break Frame::AcceptReuse1M;
            }
            Frame::AcceptDeflate1M
                if ready
                    .as_ref()
                    .is_some_and(|offer| offer.batch.manifest.deflate_1m) =>
            {
                break Frame::AcceptDeflate1M;
            }
            Frame::AcceptPrehashed
                if ready
                    .as_ref()
                    .is_some_and(|offer| offer.batch.manifest.is_streaming()) =>
            {
                break Frame::AcceptPrehashed;
            }
            Frame::Waiting => {
                if let Some(preparation) = &preparation {
                    if ready.is_none()
                        && let Some(result) =
                            receive_preparation(&preparation.ready, Duration::ZERO)
                    {
                        match result {
                            Ok(offer) => ready = Some(offer),
                            Err(error) => {
                                emit(updates, Event::AwaitingApproval(false));
                                return withdraw_offer(stream, updates, error);
                            }
                        }
                    }
                    write_frame(stream, Frame::Waiting)?;
                }
            }
            Frame::Decline => {
                emit(updates, Event::AwaitingApproval(false));
                emit(updates, Event::Error(SessionError::Declined));
                return Ok(());
            }
            _ => bail!("Unexpected response to the transfer offer"),
        }
    };
    emit(updates, Event::AwaitingApproval(false));
    let PreparedOffer { mut batch, frame } = match ready {
        Some(offer) => offer,
        None => {
            let preparation = preparation
                .as_ref()
                .context("Missing transfer preparation")?;
            let Some(offer) = wait_for_preparation(stream, updates, preparation)? else {
                return Ok(());
            };
            offer
        }
    };
    if preparation.is_some() {
        stream.write_all(&frame)?;
        stream.flush()?;
    }
    drop(frame);
    // Both features are opt-in. A previous receiver may know only deflate.
    batch.manifest.reuse_1m = matches!(acceptance, Frame::AcceptReuse1M);
    batch.manifest.deflate_1m &=
        matches!(acceptance, Frame::AcceptDeflate1M | Frame::AcceptReuse1M);
    let batch = if matches!(acceptance, Frame::AcceptPrehashed) {
        let preparation = prepare_legacy_retry(batch, updates);
        let Some(PreparedOffer { batch, frame }) =
            wait_for_preparation(stream, updates, &preparation)?
        else {
            return Ok(());
        };
        stream.write_all(&frame)?;
        stream.flush()?;
        batch
    } else {
        batch
    };
    emit(
        updates,
        Event::Sending {
            items: batch.items(),
            bytes: batch.bytes,
            destination,
        },
    );
    transfer::send(
        stream,
        &batch,
        resume_verification(updates, protocol, false),
        progress(updates, false, &batch.manifest),
    )
    .context("Sending files failed")?;
    stream.flush()?;
    let Frame::Receipt(mut summary) = read_frame(stream)? else {
        bail!("Missing transfer receipt");
    };
    ensure!(
        summary.reused_bytes <= batch.bytes,
        "Invalid reuse count in transfer receipt"
    );
    for line in summary.renamed.iter_mut().chain(&mut summary.skipped) {
        *line = transfer::display_name(line);
    }
    emit(
        updates,
        Event::Completed {
            receiving: false,
            summary,
        },
    );
    write_frame(stream, Frame::ReceiptConfirmed)?;
    Ok(())
}

fn wait_for_preparation(
    stream: &mut impl Write,
    updates: &Updates,
    preparation: &PendingOffer,
) -> Result<Option<PreparedOffer>> {
    loop {
        match receive_preparation(&preparation.ready, OFFER_HEARTBEAT) {
            Some(Ok(offer)) => return Ok(Some(offer)),
            Some(Err(error)) => {
                withdraw_offer(stream, updates, error)?;
                return Ok(None);
            }
            None => write_frame(stream, Frame::Waiting)?,
        }
    }
}

fn prepare_legacy_retry(mut batch: Prepared, updates: &Updates) -> PendingOffer {
    let (complete, ready) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let updates = updates.clone();
    thread::spawn(move || {
        let mut report = preparation_progress(&updates, false);
        let result = batch
            .finish_hashes(&worker_cancelled, |done, total| {
                report(PreparationProgress::Checking { done, total });
            })
            .and_then(|()| PreparedOffer::encode(batch));
        let _ = complete.send(result);
    });
    PendingOffer { ready, cancelled }
}

fn withdraw_offer(stream: &mut impl Write, updates: &Updates, error: anyhow::Error) -> Result<()> {
    emit(updates, Event::Error(error.into()));
    write_frame(stream, Frame::Decline)
}

enum IncomingOffer {
    Ready(Manifest),
    Preview(OfferPreview),
}

fn incoming(
    stream: &mut impl ReadWrite,
    offer: IncomingOffer,
    destination: &Path,
    requests: &mpsc::Receiver<Request>,
    updates: &Updates,
    preparation: &mut Preparation,
    cancelled: &AtomicBool,
) -> Result<bool> {
    let (items, bytes) = match &offer {
        IncomingOffer::Ready(manifest) => {
            let bytes = transfer::describe(manifest)?;
            (manifest.items(), bytes)
        }
        IncomingOffer::Preview(preview) => {
            let items = preview
                .display_names()?
                .into_iter()
                .map(|name| transfer::TransferItem {
                    name,
                    parent: None,
                    size: None,
                })
                .collect();
            (items, preview.bytes)
        }
    };
    emit(updates, Event::Incoming { items, bytes });
    let deadline = Instant::now() + APPROVAL_TIMEOUT;
    let to = loop {
        match requests.recv_timeout(OFFER_HEARTBEAT) {
            Ok(Command::Approve(Some(to))) => {
                let to = if to.as_os_str().is_empty() {
                    destination
                } else {
                    &to
                };
                match Destination::open(to) {
                    Ok(to) => break to,
                    Err(error) => emit(updates, Event::Error(error.into())),
                }
            }
            Ok(Command::Approve(None)) => {
                write_frame(stream, Frame::Decline)?;
                emit(updates, Event::IncomingClosed { accepted: false });
                return Ok(true);
            }
            Ok(Command::Disconnect) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Ok(false);
            }
            Ok(Command::Send(paths)) => preparation.queue(paths, updates),
            Ok(_) => emit(
                updates,
                Event::Status("Respond to the incoming batch first.".into()),
            ),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if Instant::now() >= deadline {
            write_frame(stream, Frame::Decline)?;
            // Keep the error associated with the incoming offer. A local
            // batch may already be preparing behind this prompt.
            emit(
                updates,
                Event::Error(SessionError::Other("The incoming offer expired.".into())),
            );
            emit(updates, Event::IncomingClosed { accepted: false });
            return Ok(true);
        }
        write_frame(stream, Frame::Waiting)?;
        if matches!(&offer, IncomingOffer::Preview(_)) {
            match read_frame(stream)? {
                Frame::Waiting => {}
                Frame::Decline => {
                    emit(updates, Event::Error(SessionError::SenderPreparationFailed));
                    emit(updates, Event::IncomingClosed { accepted: false });
                    return Ok(true);
                }
                _ => bail!("Unexpected response while reviewing the offer"),
            }
        }
    };
    let prehashed = match &offer {
        IncomingOffer::Ready(manifest) => to.has_prehashed_progress(manifest)?,
        IncomingOffer::Preview(_) => false,
    };
    let compressed = !prehashed
        && preparation.usb_transport.is_some()
        && matches!(&offer, IncomingOffer::Ready(m) if m.deflate_1m);
    let reuse = !prehashed
        && preparation.usb_transport.is_some()
        && matches!(&offer, IncomingOffer::Ready(m) if m.reuse_1m);
    // Only a desktop offer with folder labels understands this optional reply.
    // Never disclose the chosen save folder before approval or on a decline.
    if preparation.share_locations
        && matches!(&offer, IncomingOffer::Ready(m) if !m.source_folders.is_empty())
    {
        let label = to.folder_label();
        if label.len() <= transfer::MAX_FOLDER_LABEL {
            write_frame(stream, Frame::SaveFolder(label))?;
        }
    }
    write_frame(
        stream,
        if prehashed {
            Frame::AcceptPrehashed
        } else if reuse {
            Frame::AcceptReuse1M
        } else if compressed {
            Frame::AcceptDeflate1M
        } else {
            Frame::Accept
        },
    )?;
    emit(updates, Event::IncomingClosed { accepted: true });
    let mut manifest = match offer {
        IncomingOffer::Ready(initial) if prehashed => {
            let Some(manifest) = read_prehashed_offer(stream, updates)? else {
                return Ok(true);
            };
            initial.verify_prehashed_offer(&manifest)?;
            manifest
        }
        IncomingOffer::Ready(manifest) => manifest,
        IncomingOffer::Preview(preview) => {
            let Some(manifest) = read_prehashed_offer(stream, updates)? else {
                return Ok(true);
            };
            preview.verify(&manifest)?;
            manifest
        }
    };
    manifest.deflate_1m = compressed;
    manifest.reuse_1m = reuse;
    let summary = transfer::receive(
        stream,
        &manifest,
        &to,
        cancelled,
        resume_verification(updates, preparation.protocol, true),
        progress(updates, true, &manifest),
    )
    .context("Receiving files failed")?;
    let receipt = (|| {
        write_receipt(stream, &summary)?;
        let Frame::ReceiptConfirmed = read_frame(stream)? else {
            bail!("Missing transfer receipt confirmation");
        };
        transfer::confirm_receipt(&to, &manifest)
    })();
    emit(
        updates,
        Event::Completed {
            receiving: true,
            summary,
        },
    );
    receipt?;
    Ok(true)
}

fn read_prehashed_offer(stream: &mut impl Read, updates: &Updates) -> Result<Option<Manifest>> {
    loop {
        match read_frame(stream)? {
            Frame::Waiting => {}
            Frame::Offer(manifest) if !manifest.is_streaming() => return Ok(Some(manifest)),
            Frame::Decline => {
                emit(updates, Event::Error(SessionError::SenderPreparationFailed));
                return Ok(None);
            }
            _ => bail!("Unexpected response while preparing the transfer"),
        }
    }
}

struct PreparedOffer {
    batch: Prepared,
    frame: Vec<u8>,
}

impl PreparedOffer {
    fn encode(mut batch: Prepared) -> Result<Self> {
        let frame = loop {
            match encode_frame(Frame::<&Manifest>::Offer(&batch.manifest)) {
                Err(error)
                    if frame_too_large(&error) && !batch.manifest.source_folders.is_empty() =>
                {
                    batch.manifest.source_folders.clear();
                }
                Err(error) if frame_too_large(&error) && batch.manifest.reuse_1m => {
                    batch.manifest.reuse_1m = false;
                }
                Err(error) if frame_too_large(&error) && batch.manifest.deflate_1m => {
                    batch.manifest.deflate_1m = false;
                }
                Err(error) if frame_too_large(&error) && batch.omit_checkpoints() => {}
                result => break result?,
            }
        };
        Ok(Self { batch, frame })
    }
}

enum OutgoingOffer {
    Ready(PreparedOffer),
    Preview {
        frame: Vec<u8>,
        preparation: PendingOffer,
    },
}

struct PendingOffer {
    ready: mpsc::Receiver<Result<PreparedOffer>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for PendingOffer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

fn receive_preparation<T>(ready: &mpsc::Receiver<Result<T>>, wait: Duration) -> Option<Result<T>> {
    match ready.recv_timeout(wait) {
        Ok(result) => Some(result),
        Err(mpsc::RecvTimeoutError::Disconnected) => Some(Err(anyhow::anyhow!(
            "Source preparation ended unexpectedly"
        ))),
        Err(mpsc::RecvTimeoutError::Timeout) => None,
    }
}

#[derive(Default)]
struct Preparation {
    waiting: VecDeque<Vec<SelectedSource>>,
    store: Option<PairingStore>,
    pending: Option<mpsc::Receiver<Result<OutgoingOffer>>>,
    cancelled: Arc<AtomicBool>,
    protocol: Protocol,
    usb_transport: Option<network::Transport>,
    share_locations: bool,
}

impl Preparation {
    fn queue(&mut self, paths: Vec<SelectedSource>, updates: &Updates) {
        self.waiting.push_back(paths);
        self.start_next(updates);
    }

    fn start_next(&mut self, updates: &Updates) {
        // Keep the original selections until each batch gets its turn.
        if self.pending.is_some() {
            return;
        }
        let Some(selection) = self.waiting.pop_front() else {
            return;
        };
        let (ready, prepared) = mpsc::channel();
        self.cancelled = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&self.cancelled);
        let protocol = self.protocol;
        let usb_transport = self.usb_transport;
        let share_locations = self.share_locations;
        let store = self.store.clone();
        self.pending = Some(prepared);
        emit(updates, Event::Status("Preparing files…".into()));
        let updates = updates.clone();
        thread::spawn(move || {
            let mut report = preparation_progress(&updates, false);
            let mut deferred = None;
            let offer = (|| {
                let mut batch = transfer::scan_selected(
                    &selection,
                    store.as_ref(),
                    &cancelled,
                    |files, bytes| {
                        report(PreparationProgress::Scanning { files, bytes });
                    },
                )?;
                if protocol.streaming() && batch.bytes >= MIN_PREVIEW_BYTES {
                    batch.enable_streaming(&selection)?;
                } else {
                    if protocol == Protocol::Preview && batch.bytes >= MIN_PREVIEW_BYTES {
                        let preview = batch.preview();
                        let frame = encode_frame(Frame::<Manifest>::Preview(preview))?;
                        let (complete, result) = mpsc::channel();
                        let preparation = PendingOffer {
                            ready: result,
                            cancelled: Arc::clone(&cancelled),
                        };
                        ready
                            .send(Ok(OutgoingOffer::Preview { frame, preparation }))
                            .map_err(|_| anyhow::anyhow!("Transfer preparation canceled"))?;
                        deferred = Some(complete);
                    }
                    batch.finish_hashes(&cancelled, |done, total| {
                        report(PreparationProgress::Checking { done, total });
                    })?;
                }
                if share_locations {
                    batch.offer_locations();
                }
                if let Some(transport) = usb_transport {
                    batch.manifest.offer_compression();
                    batch.manifest.reuse_1m = batch.bytes > 0;
                    if let network::Transport::Usb3(rate) = transport {
                        batch.usb3_speed = Some(rate);
                    }
                }
                PreparedOffer::encode(batch)
            })();
            if let Some(complete) = deferred {
                let _ = complete.send(offer);
            } else {
                let _ = ready.send(offer.map(OutgoingOffer::Ready));
            }
        });
    }

    fn take_ready(&mut self, deadline: Instant) -> Option<Result<OutgoingOffer>> {
        let wait = deadline.saturating_duration_since(Instant::now());
        let result = receive_preparation(self.pending.as_ref()?, wait)?;
        self.pending = None;
        Some(result)
    }
}

impl Drop for Preparation {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

// AppleUSBDeviceNCM exposes the adapter on macOS without a reliable bus
// speed. Prefer a measured local rate. Peer reports never choose an adapter,
// change driver settings, or override a local measurement.
fn exchange_rate(
    stream: &mut dyn ReadWrite,
    local: network::Transport,
) -> io::Result<network::Transport> {
    stream.write_all(&local.usb_mbps().to_be_bytes())?;
    stream.flush()?;
    let rate = read_array(stream)?;
    Ok(if local == network::Transport::Usb {
        network::Transport::usb_rate(u16::from_be_bytes(rate))
    } else {
        local
    })
}

fn run(
    (tcp, client): (TcpStream, bool),
    (mut transport, interface): (network::Transport, &str),
    destination: &Path,
    requests: &mpsc::Receiver<Request>,
    updates: &Updates,
    cancelled: &AtomicBool,
    pairing: Option<(&PairingStore, bool)>,
) -> Result<()> {
    let automatic = pairing.is_some_and(|(_, automatic)| automatic);
    let device = pairing
        .map(|(s, _)| s.identity().map(|id| (s, id)))
        .transpose()?;
    let mut channel = secure(
        tcp,
        client,
        device.as_ref().map(|(_, id)| id),
        automatic,
        transport != network::Transport::Thunderbolt,
    )?;
    if !authorize(&mut channel, device, requests, updates, cancelled)?
        || cancelled.load(Ordering::Relaxed)
    {
        return Ok(());
    }
    let Channel {
        mut stream,
        protocol,
        details,
        peer,
        ..
    } = channel;
    if details != PeerDetails::None {
        let detected = exchange_rate(&mut *stream, transport)?;
        if detected != transport {
            transport = detected;
            emit(
                updates,
                Event::Link(network::LinkStatus::Using(transport, interface.to_owned())),
            );
        }
    }
    let peer_name = if details == PeerDetails::RateAndName {
        computer_name::exchange(&mut *stream, &computer_name::local())?
    } else {
        None
    };
    emit(updates, Event::Paired { peer_name });

    let mut offer_turn = client;
    let mut preparation = Preparation {
        waiting: VecDeque::new(),
        store: pairing.map(|(store, _)| store.clone()),
        pending: None,
        cancelled: Arc::new(AtomicBool::new(false)),
        protocol,
        usb_transport: protocol.allows_usb_features(transport).then_some(transport),
        share_locations: peer.is_some(),
    };
    while !cancelled.load(Ordering::Relaxed) {
        preparation.start_next(updates);
        // Keep the idle-turn limit while waking promptly for a local
        // command or a prepared batch.
        let deadline = Instant::now() + POLL_INTERVAL;
        let wait = if offer_turn && preparation.pending.is_none() {
            POLL_INTERVAL
        } else {
            Duration::ZERO
        };
        match requests.recv_timeout(wait) {
            Ok(Command::Send(paths)) => preparation.queue(paths, updates),
            Ok(Command::Disconnect) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if offer_turn {
            if let Some(result) = preparation.take_ready(deadline) {
                match result {
                    Ok(batch) => outgoing(&mut stream, batch, updates, protocol)?,
                    Err(error) => {
                        emit(updates, Event::Error(error.into()));
                        write_frame(&mut stream, Frame::Idle)?;
                    }
                }
            } else {
                write_frame(&mut stream, Frame::Idle)?;
            }
        } else {
            let offer = match read_frame(&mut stream)? {
                Frame::Offer(manifest) if !manifest.is_streaming() || protocol.streaming() => {
                    Some(IncomingOffer::Ready(manifest))
                }
                Frame::Preview(preview) if protocol != Protocol::Legacy => {
                    Some(IncomingOffer::Preview(preview))
                }
                Frame::Idle => None,
                _ => bail!("Unexpected frame outside a transfer"),
            };
            if let Some(offer) = offer
                && !incoming(
                    &mut stream,
                    offer,
                    destination,
                    requests,
                    updates,
                    &mut preparation,
                    cancelled,
                )?
            {
                return Ok(());
            }
        }
        offer_turn = !offer_turn;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
