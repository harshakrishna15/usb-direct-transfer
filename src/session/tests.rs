use super::connection::{
    NAME_PROTOCOL, PARALLEL_RESUME_PROTOCOL, RATE_PROTOCOL, handshake, pairing_code,
};
use super::*;
use crate::pairing::Identity;
use serde::Deserialize;
use std::fs;
use std::net::TcpListener;
use std::sync::mpsc::Receiver;

#[test]
fn queues_session_events_before_waking_the_ui() {
    let (send, events) = mpsc::channel();
    let (notified, observed) = mpsc::channel();
    let updates = Updates {
        send,
        notify: Arc::new(Mutex::new(move || {
            notified.send(events.try_recv().unwrap()).unwrap();
        })),
    };
    emit(&updates, Event::Paired { peer_name: None });
    assert!(matches!(observed.try_recv(), Ok(Event::Paired { .. })));
}

struct Endpoint {
    commands: CommandSender,
    events: Receiver<Event>,
    socket: TcpStream,
}

impl Endpoint {
    fn next<T>(&self, select: impl Fn(Event) -> Option<T>) -> T {
        loop {
            let event = self.events.recv_timeout(Duration::from_secs(30)).unwrap();
            match event {
                Event::Error(error) => panic!("{error:#}"),
                Event::Disconnected => panic!("Unexpected disconnect"),
                _ => {
                    if let Some(value) = select(event) {
                        return value;
                    }
                }
            }
        }
    }

    fn approve_batch(&self) {
        self.next(|event| matches!(event, Event::Incoming { .. }).then_some(()));
        self.commands
            .send(Command::Approve(Some(PathBuf::new())))
            .unwrap();
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

fn endpoint(socket: TcpStream, client: bool, to: PathBuf) -> Endpoint {
    endpoint_with_store(socket, client, to, None)
}

fn endpoint_with_store(
    socket: TcpStream,
    client: bool,
    to: PathBuf,
    store: Option<(PairingStore, bool)>,
) -> Endpoint {
    endpoint_on(
        socket,
        client,
        to,
        store,
        (network::Transport::Usb2, "test"),
    )
}

fn endpoint_on(
    socket: TcpStream,
    client: bool,
    to: PathBuf,
    store: Option<(PairingStore, bool)>,
    link: (network::Transport, &'static str),
) -> Endpoint {
    endpoint_with_notify(socket, client, to, store, link, || {})
}

fn endpoint_with_notify(
    socket: TcpStream,
    client: bool,
    to: PathBuf,
    store: Option<(PairingStore, bool)>,
    link: (network::Transport, &'static str),
    notify: impl Fn() + Send + 'static,
) -> Endpoint {
    let (commands, requests) = CommandSender::channel(store.as_ref().map(|(store, _)| store));
    let (send, events) = mpsc::channel();
    let updates = Updates {
        send,
        notify: Arc::new(Mutex::new(notify)),
    };
    let worker_socket = socket.try_clone().unwrap();
    thread::spawn(move || {
        if let Err(error) = run(
            (worker_socket, client),
            link,
            &to,
            &requests,
            &updates,
            &AtomicBool::new(false),
            store.as_ref().map(|(store, auto)| (store, *auto)),
        ) {
            emit(&updates, Event::Error(error.into()));
        }
        emit(&updates, Event::Disconnected);
    });
    Endpoint {
        commands,
        events,
        socket,
    }
}

fn loopback() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    (client, server)
}

fn connected(to: &Path) -> (Endpoint, Endpoint) {
    let left_to = to.join("left-output");
    let right_to = to.join("right-output");
    fs::create_dir_all(&left_to).unwrap();
    fs::create_dir_all(&right_to).unwrap();
    let (client, server) = loopback();
    (
        endpoint(client, true, left_to),
        endpoint(server, false, right_to),
    )
}

fn pair(left: &Endpoint, right: &Endpoint) {
    fn take_code(event: Event) -> Option<String> {
        match event {
            Event::PairCode(code) => Some(code),
            _ => None,
        }
    }
    assert_eq!(left.next(take_code), right.next(take_code));
    left.commands.send(Command::Confirm(true)).unwrap();
    assert!(
        left.events
            .recv_timeout(Duration::from_millis(300))
            .is_err()
    );
    right.commands.send(Command::Confirm(true)).unwrap();
    for peer in [left, right] {
        peer.next(|event| matches!(event, Event::Paired { .. }).then_some(()));
    }
}

#[test]
fn unplug_while_awaiting_approval_reports_connection_loss() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("photo.jpg");
    fs::write(&file, b"sample")?;
    let (sender, receiver) = connected(temp.path());
    pair(&sender, &receiver);
    sender.commands.send(Command::Send(vec![file]))?;
    receiver.next(|event| matches!(event, Event::Incoming { .. }).then_some(()));
    sender.next(|event| matches!(event, Event::AwaitingApproval(true)).then_some(()));
    receiver.socket.shutdown(Shutdown::Both)?;
    let next = || sender.events.recv_timeout(Duration::from_secs(5));
    let event = next()?;
    assert!(
        matches!(event, Event::Error(SessionError::ConnectionLost(_))),
        "{event:?}"
    );
    assert!(matches!(next()?, Event::Disconnected));
    Ok(())
}

#[test]
fn a_missing_source_preserves_the_actual_path_for_the_queue() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("example: missing.txt");
    let error = transfer::scan_batch(
        std::slice::from_ref(&path),
        &AtomicBool::new(false),
        |_, _| {},
    )
    .err()
    .context("Expected a missing source")?;
    assert!(
        matches!(SessionError::from(error), SessionError::Unreadable { path: p, .. } if p == path)
    );
    Ok(())
}

#[test]
fn sessions_without_device_pairing_do_not_share_folder_labels() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("example.txt");
    fs::write(&file, b"data")?;
    let (sender, receiver) = connected(temp.path());
    pair(&sender, &receiver);
    sender.commands.send(Command::Send(vec![file]))?;
    let items = receiver.next(|event| match event {
        Event::Incoming { items, .. } => Some(items),
        _ => None,
    });
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "example.txt");
    assert!(items[0].parent.is_none());
    receiver
        .commands
        .send(Command::Approve(Some(PathBuf::new())))?;
    let destination = sender.next(|event| match event {
        Event::Sending { destination, .. } => Some(destination),
        _ => None,
    });
    assert!(destination.is_none());
    sender.next(|event| matches!(event, Event::Completed { .. }).then_some(()));
    assert_eq!(
        fs::read(temp.path().join("right-output/example.txt"))?,
        b"data"
    );
    Ok(())
}

#[cfg(unix)]
mod desktop;

#[test]
fn paired_reports_the_remote_name_only_with_a_compatible_peer() -> Result<()> {
    use network::Transport::{Thunderbolt, Usb2};
    let tmp = tempfile::tempdir()?;
    for (link, version, expected) in [
        (Usb2, NAME_PROTOCOL, Some("Zoë’s MacBook")),
        (Thunderbolt, NAME_PROTOCOL, Some("Studio PC")),
        (Usb2, RATE_PROTOCOL, None),
        (Thunderbolt, PARALLEL_RESUME_PROTOCOL, None),
    ] {
        let (client, server) = loopback();
        let app = endpoint_on(client, true, tmp.path().into(), None, (link, "test"));
        let Channel {
            mut stream,
            binding,
            ..
        } = handshake(server, false, None, false, vec![version.to_vec()])?;
        let code = app.next(|event| match event {
            Event::PairCode(code) => Some(code),
            _ => panic!("Expected code before sharing details"),
        });
        assert_eq!(code, pairing_code(binding));
        app.commands.send(Command::Confirm(true))?;
        loop {
            let mut answer = [0];
            stream.read_exact(&mut answer)?;
            assert!(answer[0] <= 1);
            stream.write_all(&[1])?;
            stream.flush()?;
            if answer == [1] {
                break;
            }
        }
        if version != PARALLEL_RESUME_PROTOCOL {
            exchange_rate(&mut *stream, link)?;
        }
        if let Some(name) = expected {
            let received = computer_name::exchange(&mut *stream, name)?;
            assert_eq!(received.unwrap_or_default(), computer_name::local());
        }
        let reported = app.next(|event| match event {
            Event::Paired { peer_name } => Some(peer_name),
            _ => None,
        });
        assert_eq!(reported.as_deref(), expected);
        // Older peers must get the normal first frame without extra bytes.
        assert!(matches!(read_frame(&mut stream)?, Frame::Idle));
    }
    Ok(())
}

#[test]
fn name_negotiation_preserves_pairing_modes_on_usb_and_thunderbolt() -> Result<()> {
    let mut a = Identity::generate()?;
    let mut b = Identity::generate()?;
    for pinned in [false, true] {
        if pinned {
            a.peer = Some(b.fingerprint());
            b.peer = Some(a.fingerprint());
        }
        for (client_usb, server_usb) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let (client, server) = loopback();
            thread::scope(|scope| -> Result<()> {
                let dial = scope.spawn(|| secure(client, true, Some(&a), true, client_usb));
                let right = secure(server, false, Some(&b), true, server_usb)?;
                let left = dial.join().unwrap()?;
                assert_eq!(left.binding, right.binding);
                for (channel, other) in [(left, &b), (right, &a)] {
                    assert!(channel.protocol == Protocol::ParallelResume);
                    assert_eq!(channel.peer, Some(other.fingerprint()));
                    assert_eq!(channel.first_cable, !pinned);
                    assert_eq!(channel.details, PeerDetails::RateAndName);
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[test]
fn rate_exchange_only_fills_in_an_unknown_usb_rate() -> Result<()> {
    use network::{Transport::*, Usb3Speed::*};
    for (local, peer, expected) in [
        (Usb, 480u16, Usb2),
        (Usb, 5000, Usb3(Gbps5)),
        (Usb, 10000, Usb3(Gbps10)),
        (Usb, 20000, Usb3(Gbps20)),
        (Usb, 0, Usb),
        (Usb, u16::MAX, Usb),
        (Usb2, 20000, Usb2),
        (Usb3(Gbps5), 480, Usb3(Gbps5)),
        (Thunderbolt, 10000, Thunderbolt),
    ] {
        let mut io = io::Cursor::new([0; 4]);
        io.get_mut()[2..].copy_from_slice(&peer.to_be_bytes());
        assert_eq!(exchange_rate(&mut io, local)?, expected);
        assert_eq!(&io.get_ref()[..2], &local.usb_mbps().to_be_bytes());
    }
    assert!(exchange_rate(&mut io::Cursor::new([0; 3]), Usb).is_err());
    Ok(())
}

#[test]
fn compression_requires_usb_and_agreement_in_both_directions() -> Result<()> {
    use network::{Transport, Usb3Speed::*};
    let protocol = Protocol::ParallelResume;
    for usb in [
        Transport::Usb2,
        Transport::Usb3(Gbps5),
        Transport::Usb3(Gbps10),
        Transport::Usb3(Gbps20),
    ] {
        assert!(protocol.allows_usb_features(usb));
        for old in [Protocol::Legacy, Protocol::Preview, Protocol::Streaming] {
            assert!(!old.allows_usb_features(usb));
        }
    }
    assert!(!protocol.allows_usb_features(Transport::Thunderbolt));
    assert_eq!(
        protocol.allows_usb_features(Transport::Usb),
        cfg!(target_os = "macos")
    );
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("example.txt");
    let data = [b'a'; 8192];
    fs::write(&source, data)?;
    let (send, _events) = mpsc::channel();
    let updates = Updates {
        send,
        notify: Arc::new(Mutex::new(|| {})),
    };
    for (advertise, unsolicited) in [
        (false, Some(Frame::AcceptDeflate1M)),
        (false, Some(Frame::AcceptReuse1M)),
        (true, None),
    ] {
        let mut batch = transfer::prepare(std::slice::from_ref(&source), &AtomicBool::new(false))?;
        if advertise {
            batch.manifest.offer_compression();
        }
        let offer = OutgoingOffer::Ready(PreparedOffer::encode(batch)?);
        let (mut sender, mut receiver) = loopback();
        sender.set_read_timeout(Some(Duration::from_secs(5)))?;
        receiver.set_read_timeout(Some(Duration::from_secs(5)))?;
        thread::scope(|scope| -> Result<()> {
            let job = scope.spawn(|| outgoing(&mut sender, offer, &updates, protocol));
            assert!(
                matches!(read_frame(&mut receiver)?, Frame::Offer(m) if m.deflate_1m == advertise)
            );
            if let Some(frame) = unsolicited {
                write_frame(&mut receiver, frame)?;
                let error = job.join().unwrap().unwrap_err();
                assert!(error.to_string().contains("Unexpected response"));
                return Ok(());
            }
            // A previous release ignores the optional field, requests file
            // zero, and expects exactly the original payload before receipt.
            write_frame(&mut receiver, Frame::Accept)?;
            receiver.write_all(&1u32.to_be_bytes())?;
            receiver.write_all(&0u32.to_be_bytes())?;
            let mut raw = [0; 8192];
            receiver.read_exact(&mut raw)?;
            assert_eq!(raw, data);
            receiver.write_all(&0u32.to_be_bytes())?;
            write_frame(&mut receiver, Frame::Receipt(Summary::default()))?;
            assert!(matches!(
                read_frame(&mut receiver)?,
                Frame::ReceiptConfirmed
            ));
            job.join().unwrap()
        })?;
    }
    Ok(())
}

#[test]
fn reports_files_found_and_hash_progress_before_copying() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("example.bin");
    let bytes = 2 * 1024 * 1024;
    fs::File::create(&source)?.set_len(bytes)?;
    let (left, right) = connected(temp.path());
    pair(&left, &right);

    left.commands.send(Command::Send(vec![source]))?;
    let found = left.next(|event| match event {
        Event::Preparing {
            receiving: false,
            progress: PreparationProgress::Scanning { files: 1, bytes },
        } => Some(bytes),
        _ => None,
    });
    assert_eq!(found, bytes);
    for expected in [0, bytes] {
        let sample = left.next(|event| match event {
            Event::Preparing {
                receiving: false,
                progress: PreparationProgress::Checking { done, total },
            } if done == expected => Some(total),
            Event::AwaitingApproval(true) => panic!("Missing preparation progress"),
            _ => None,
        });
        assert_eq!(sample, bytes);
    }
    left.next(|event| matches!(event, Event::AwaitingApproval(true)).then_some(()));
    right.approve_batch();
    right.next(|event| {
        matches!(
            event,
            Event::Completed {
                receiving: true,
                ..
            }
        )
        .then_some(())
    });
    Ok(())
}

#[test]
fn declining_an_early_offer_cancels_pending_preparation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("archive.bin");
    fs::write(&source, b"payload")?;
    let mut preview = None;
    transfer::prepare_with_preview(&[source], &AtomicBool::new(false), |offer| {
        preview = Some(offer);
        Ok(())
    })?;
    let frame = encode_frame(Frame::<Manifest>::Preview(preview.unwrap()))?;
    let (mut sender, mut receiver) = loopback();
    sender.set_read_timeout(Some(Duration::from_secs(5)))?;
    receiver.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (_complete, ready) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let preparation = PendingOffer {
        ready,
        cancelled: Arc::clone(&cancelled),
    };
    let (send, _events) = mpsc::channel();
    let updates = Updates {
        send,
        notify: Arc::new(Mutex::new(|| {})),
    };
    thread::scope(|scope| -> Result<()> {
        let outgoing = scope.spawn(move || {
            outgoing(
                &mut sender,
                OutgoingOffer::Preview { frame, preparation },
                &updates,
                Protocol::Preview,
            )
        });
        assert!(matches!(read_frame(&mut receiver)?, Frame::Preview(_)));
        write_frame(&mut receiver, Frame::Waiting)?;
        assert!(matches!(read_frame(&mut receiver)?, Frame::Waiting));
        write_frame(&mut receiver, Frame::Decline)?;
        outgoing.join().unwrap()
    })?;
    assert!(cancelled.load(Ordering::Relaxed));
    Ok(())
}

#[test]
fn unavailable_save_folder_keeps_the_offer_open() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("photo.jpg");
    fs::write(&source, b"picture")?;
    let unavailable = temp.path().join("unavailable");
    fs::create_dir_all(unavailable.join(".usb-direct-transfer"))?;

    let (left, right) = connected(temp.path());
    pair(&left, &right);
    left.commands.send(Command::Send(vec![source]))?;
    right.next(|event| matches!(event, Event::Incoming { .. }).then_some(()));
    right.commands.send(Command::Approve(Some(unavailable)))?;
    let error = loop {
        match right.events.recv_timeout(Duration::from_secs(30))? {
            Event::Error(error) => break error,
            Event::IncomingClosed { .. } | Event::Disconnected => {
                bail!("An unavailable destination closed the offer")
            }
            _ => {}
        }
    };
    assert!(
        error.to_string().contains("Unrecognized staging folder"),
        "{error}"
    );

    right
        .commands
        .send(Command::Approve(Some(PathBuf::new())))?;
    for (peer, receiving_side) in [(&right, true), (&left, false)] {
        peer.next(|event| {
            matches!(event, Event::Completed { receiving, .. } if receiving == receiving_side)
                .then_some(())
        });
    }
    assert_eq!(
        fs::read(temp.path().join("right-output/photo.jpg"))?,
        b"picture"
    );
    Ok(())
}

#[test]
fn large_receipt_preserves_counts_and_can_be_read_by_older_peers() -> Result<()> {
    #[derive(Deserialize)]
    struct OldSummary {
        renamed: Vec<String>,
        skipped: Vec<String>,
    }

    #[derive(Deserialize)]
    enum OldFrame {
        Receipt(OldSummary),
    }

    let original_name = "Catalog export ".repeat(15) + "daily records and photos";
    let summary = Summary {
        renamed: vec![format!("{original_name} -> {original_name} (2)"); 34_000],
        skipped: vec![format!("{original_name} (symbolic link)"); 8_000],
        ..Summary::default()
    };
    assert!(frame_too_large(
        &encode_frame(Frame::<Manifest, _>::Receipt(&summary)).unwrap_err()
    ));

    let mut wire = Vec::new();
    write_receipt(&mut wire, &summary)?;
    let Frame::Receipt(report) = read_frame(&mut wire.as_slice())? else {
        bail!("Missing receipt")
    };
    assert!(report.additional_renamed > 0);
    assert!(report.additional_skipped > 0);
    assert_eq!(
        report.renamed.len() + report.additional_renamed,
        summary.renamed.len()
    );
    assert_eq!(
        report.skipped.len() + report.additional_skipped,
        summary.skipped.len()
    );
    assert_eq!(report.renamed.first(), summary.renamed.first());
    assert_eq!(report.skipped.first(), summary.skipped.first());
    let OldFrame::Receipt(old_report) = serde_json::from_slice(&wire[4..])?;
    assert_eq!(old_report.renamed, report.renamed);
    assert_eq!(old_report.skipped, report.skipped);
    Ok(())
}

#[test]
fn oversized_offer_does_not_end_the_session() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("photos");
    let mut folder = source.clone();
    for _ in 0..6 {
        folder.push("a".repeat(120));
    }
    fs::create_dir_all(&folder)?;
    for index in 0..20_000 {
        fs::File::create(folder.join(format!("photo-{index:05}.jpg")))?;
    }
    let small = temp.path().join("small.txt");
    fs::write(&small, b"ready")?;
    let (left, right) = connected(temp.path());
    pair(&left, &right);

    left.commands.send(Command::Send(vec![source]))?;
    let error = loop {
        match left.events.recv_timeout(Duration::from_secs(30))? {
            Event::Error(error) => break error,
            Event::Disconnected => bail!("The session ended before the batch was rejected"),
            _ => {}
        }
    };
    assert!(error.to_string().contains("batch"), "{error}");

    left.commands.send(Command::Send(vec![small]))?;
    right.approve_batch();
    right.next(|event| {
        matches!(
            event,
            Event::Completed {
                receiving: true,
                ..
            }
        )
        .then_some(())
    });
    assert_eq!(
        fs::read(temp.path().join("right-output/small.txt"))?,
        b"ready"
    );
    Ok(())
}

fn receive_until_canceled(
    batch: &Prepared,
    output: &Path,
    cancel_at: impl Fn(u64, u64) -> bool,
) -> Result<()> {
    let (sender, receiver) = loopback();
    let sender_socket = sender.try_clone()?;
    let (finished, outcome) = mpsc::channel();
    let control = ConnectionControl::default();
    control.attach(&receiver)?;
    thread::scope(|scope| -> Result<()> {
        scope.spawn(|| {
            let result = secure(sender, true, None, false, false).and_then(
                |Channel {
                     mut stream,
                     protocol,
                     ..
                 }| {
                    transfer::send(
                        &mut stream,
                        batch,
                        ResumeVerification::silent(protocol == Protocol::ParallelResume),
                        |_| {},
                    )
                },
            );
            let _ = finished.send(result);
        });
        let Channel {
            mut stream,
            protocol,
            ..
        } = secure(receiver, false, None, false, false)?;
        let destination = Destination::open(output)?;
        let received = transfer::receive(
            &mut stream,
            &batch.manifest,
            &destination,
            &control.cancelled,
            ResumeVerification::silent(protocol == Protocol::ParallelResume),
            |sample| {
                if cancel_at(sample.done, sample.total) {
                    control.close(true);
                }
            },
        );
        drop(stream);
        let sent = outcome.recv_timeout(Duration::from_secs(5));
        if sent.is_err() {
            let _ = sender_socket.shutdown(Shutdown::Both);
        }
        assert!(control.cancelled.load(Ordering::Relaxed));
        assert!(received.is_err());
        assert!(
            sent.context("Sender kept writing after the download was canceled")?
                .is_err()
        );
        Ok(())
    })
}

#[cfg(unix)]
mod reuse;

#[test]
fn canceling_a_download_preserves_verified_files_and_checkpoints_for_retry() -> Result<()> {
    retry_after_cancel(false, false, false)
}

#[test]
fn streaming_retry_reuses_the_saved_prefix() -> Result<()> {
    retry_after_cancel(true, false, false)
}

#[test]
fn streaming_retry_keeps_checkpoints_before_damaged_data() -> Result<()> {
    retry_after_cancel(true, true, false)
}

#[test]
fn compressed_retry_validates_original_offsets_and_damaged_data() -> Result<()> {
    retry_after_cancel(true, true, true)
}

fn retry_after_cancel(streaming: bool, damaged_prefix: bool, compressed: bool) -> Result<()> {
    use std::io::{Seek, SeekFrom};

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let folder = root.join("batch");
    let output = root.join("right-output");
    fs::create_dir(&folder)?;
    fs::create_dir(&output)?;
    let first = b"already verified";
    fs::write(folder.join("a.txt"), first)?;
    let large_path = folder.join("b.bin");
    let large_size = 64 * 1024 * 1024;
    let checkpoint = 16 * 1024 * 1024;
    let mut large = fs::File::create(&large_path)?;
    large.set_len(large_size)?;
    large.write_all(b"first block")?;
    large.seek(SeekFrom::Start(checkpoint))?;
    large.write_all(b"second block")?;
    large.seek(SeekFrom::End(-4))?;
    large.write_all(b"tail")?;
    drop(large);
    let paths = std::slice::from_ref(&folder);
    let cancelled = AtomicBool::new(false);
    let mut batch = if streaming {
        let mut batch = transfer::scan_batch(paths, &cancelled, |_, _| {})?;
        batch.enable_streaming(paths)?;
        batch
    } else {
        transfer::prepare(paths, &cancelled)?
    };

    if compressed {
        batch.manifest.offer_compression();
        // The retry uses the ordinary USB 2 endpoints below.
        batch.usb3_speed = Some(network::Usb3Speed::Gbps20);
        assert!(batch.manifest.deflate_1m);
    }
    let stop = if damaged_prefix { 52 } else { 20 } * 1024 * 1024;
    receive_until_canceled(&batch, &output, |done, total| {
        done >= first.len() as u64 + stop && done < total
    })?;
    assert!(!output.join("batch").exists());
    let pending = transfer::pending(&output)?;
    assert_eq!(pending[0].bytes, first.len() as u64);
    assert!(pending[0].partial_bytes >= stop);
    assert!(pending[0].partial_bytes < large_size);
    if damaged_prefix {
        let mut partial = fs::OpenOptions::new().write(true).open(
            output
                .join(".usb-direct-transfer")
                .join(&pending[0].id)
                .join(".resume-2"),
        )?;
        partial.seek(SeekFrom::Start(2 * checkpoint))?;
        partial.write_all(b"damaged block")?;
    }

    let (left, right) = connected(root);
    pair(&left, &right);
    left.commands.send(Command::Send(vec![folder]))?;
    right.approve_batch();
    let checked = if streaming {
        right.next(|event| match event {
            Event::Preparing {
                receiving: true,
                progress: PreparationProgress::CheckingSaved { done, total },
            } if done == total => Some(done),
            Event::Progress {
                receiving: true, ..
            } => {
                panic!("Missing saved-data verification progress");
            }
            _ => None,
        })
    } else {
        0
    };
    let reused = right.next(|event| match event {
        Event::Progress {
            receiving: true,
            done,
            ..
        } => Some(done),
        _ => None,
    });
    assert_eq!(
        reused,
        first.len() as u64
            + if damaged_prefix {
                2 * checkpoint
            } else {
                checkpoint
            }
    );
    if streaming {
        assert_eq!(
            checked,
            first.len() as u64
                + if damaged_prefix {
                    3 * checkpoint
                } else {
                    checkpoint
                },
        );
    }
    right.next(|event| {
        matches!(
            event,
            Event::Completed {
                receiving: true,
                ..
            }
        )
        .then_some(())
    });
    assert_eq!(fs::read(output.join("batch/a.txt"))?, first);
    assert_eq!(fs::read(output.join("batch/b.bin"))?, fs::read(large_path)?);
    assert!(transfer::pending(&output)?.is_empty());
    Ok(())
}

#[test]
fn canceling_after_the_last_byte_leaves_files_ready_to_retry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let output = root.join("right-output");
    fs::create_dir(&output)?;
    let source = root.join("notes.txt");
    let data = b"received and verified";
    fs::write(&source, data)?;
    let batch = transfer::prepare(std::slice::from_ref(&source), &AtomicBool::new(false))?;

    receive_until_canceled(&batch, &output, |done, total| done == total)?;
    assert!(
        !output.join("notes.txt").exists(),
        "Canceled file was published"
    );
    let pending = transfer::pending(&output)?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].bytes, data.len() as u64);

    let (left, right) = connected(root);
    pair(&left, &right);
    left.commands.send(Command::Send(vec![source]))?;
    right.approve_batch();
    let reused = right.next(|event| match event {
        Event::Progress {
            receiving: true,
            done,
            ..
        } => Some(done),
        _ => None,
    });
    assert_eq!(reused, data.len() as u64);
    right.next(|event| {
        matches!(
            event,
            Event::Completed {
                receiving: true,
                ..
            }
        )
        .then_some(())
    });
    assert_eq!(fs::read(output.join("notes.txt"))?, data);
    assert!(transfer::pending(&output)?.is_empty());
    Ok(())
}

#[test]
fn sends_queued_during_an_incoming_offer_keep_their_order_and_approvals() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let source = |name: &str| root.join(name);
    for name in [
        "in.txt",
        "first.txt",
        "second.txt",
        "third.txt",
        "fourth.txt",
    ] {
        fs::write(source(name), name)?;
    }
    let (left, right) = connected(root);
    pair(&left, &right);
    left.commands.send(Command::Send(vec![source("in.txt")]))?;
    right.next(|event| matches!(event, Event::Incoming { .. }).then_some(()));

    // The first scan cannot become an outgoing offer until this incoming
    // prompt closes. All three sends therefore reach the same preparation.
    right
        .commands
        .send(Command::Send(vec![source("first.txt")]))?;
    right
        .commands
        .send(Command::Send(vec![source("second.txt")]))?;
    right.commands.send(Command::Send(vec![
        source("third.txt"),
        source("fourth.txt"),
    ]))?;
    right
        .commands
        .send(Command::Approve(Some(PathBuf::new())))?;
    let received = |peer: &Endpoint| {
        peer.next(|event| {
            matches!(
                event,
                Event::Completed {
                    receiving: true,
                    ..
                }
            )
            .then_some(())
        });
    };
    received(&right);
    assert_eq!(fs::read(root.join("right-output/in.txt"))?, b"in.txt");

    for batch in [
        &["first.txt"][..],
        &["second.txt"],
        &["third.txt", "fourth.txt"],
    ] {
        let names = left.next(|event| match event {
            Event::Incoming { items, .. } => {
                Some(items.into_iter().map(|item| item.name).collect::<Vec<_>>())
            }
            _ => None,
        });
        assert_eq!(names, batch);
        for name in batch {
            assert!(!root.join("left-output").join(name).exists());
        }
        left.commands.send(Command::Approve(Some(PathBuf::new())))?;
        received(&left);
        right.next(|event| {
            matches!(
                event,
                Event::Completed {
                    receiving: false,
                    ..
                }
            )
            .then_some(())
        });
        for name in batch {
            assert_eq!(
                fs::read(root.join("left-output").join(name))?,
                name.as_bytes()
            );
        }
    }
    Ok(())
}

#[test]
fn encrypted_loopback_transfers_files_and_a_folder_both_ways() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let folder = root.join("Travel");
    fs::create_dir_all(folder.join("empty")).unwrap();
    fs::write(folder.join("Résumé.txt"), b"left-hand data").unwrap();
    let right_file = root.join("right.txt");
    fs::write(&right_file, b"right-hand data").unwrap();
    let (left, right) = connected(root);
    fs::create_dir(root.join("right-output/Travel")).unwrap();
    fs::write(root.join("right-output/Travel/keep.txt"), b"original").unwrap();
    pair(&left, &right);

    left.commands.send(Command::Send(vec![folder])).unwrap();
    right.approve_batch();
    left.next(|event| {
        matches!(
            event,
            Event::Completed {
                receiving: false,
                ..
            }
        )
        .then_some(())
    });
    right
        .commands
        .send(Command::Send(vec![right_file]))
        .unwrap();
    left.approve_batch();
    right.next(|event| {
        matches!(
            event,
            Event::Completed {
                receiving: false,
                ..
            }
        )
        .then_some(())
    });

    assert_eq!(
        fs::read(root.join("right-output/Travel (2)/Résumé.txt")).unwrap(),
        b"left-hand data"
    );
    assert!(root.join("right-output/Travel (2)/empty").is_dir());
    assert_eq!(
        fs::read(root.join("right-output/Travel/keep.txt")).unwrap(),
        b"original"
    );
    assert_eq!(
        fs::read(root.join("left-output/right.txt")).unwrap(),
        b"right-hand data"
    );
}

#[test]
#[ignore = "copies a 4 GiB sparse fixture; run explicitly in release mode"]
fn encrypted_loopback_transfers_a_file_larger_than_four_gib() {
    use std::io::{Seek, SeekFrom};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let file_path = root.join("large.bin");
    let size = (4u64 << 30) + 7;
    let mut source = fs::File::create(&file_path).unwrap();
    source.set_len(size).unwrap();
    source.seek(SeekFrom::End(-7)).unwrap();
    source.write_all(b"the end").unwrap();
    source.sync_all().unwrap();
    let (left, right) = connected(root);
    pair(&left, &right);
    left.commands.send(Command::Send(vec![file_path])).unwrap();
    right.approve_batch();
    left.next(|event| {
        matches!(
            event,
            Event::Completed {
                receiving: false,
                ..
            }
        )
        .then_some(())
    });
    let mut output = fs::File::open(root.join("right-output/large.bin")).unwrap();
    assert_eq!(output.metadata().unwrap().len(), size);
    output.seek(SeekFrom::End(-7)).unwrap();
    let mut tail = [0; 7];
    output.read_exact(&mut tail).unwrap();
    assert_eq!(&tail, b"the end");
}

#[test]
fn streaming_transfer_refuses_to_confirm_a_file_changed_after_verification() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let outgoing = root.join("album");
    fs::create_dir(&outgoing)?;
    fs::write(outgoing.join("a.txt"), "first")?;
    fs::File::create(outgoing.join("b.bin"))?.set_len(MIN_PREVIEW_BYTES)?;
    let target = root.join("output");
    fs::create_dir(&target)?;
    let base = target.join(".usb-direct-transfer");
    let (client, server) = loopback();
    let left = endpoint(client, true, root.to_owned());
    // A progress notification runs synchronously on the receiver. The last
    // sample for b.bin arrives after a.txt was flushed, before publication.
    let right = endpoint_with_notify(
        server,
        false,
        target.clone(),
        None,
        (network::Transport::Usb2, "test"),
        move || {
            for item in fs::read_dir(&base).into_iter().flatten().flatten() {
                let path = item.path().join("0/a.txt");
                if fs::read(&path).ok().as_deref() == Some(b"first") {
                    fs::write(&path, b"WRONG").unwrap();
                }
            }
        },
    );
    pair(&left, &right);
    left.commands.send(Command::Send(vec![outgoing]))?;
    right.approve_batch();
    loop {
        match right.events.recv_timeout(Duration::from_secs(10))? {
            Event::Completed { .. } => bail!("Acknowledged a changed file"),
            Event::Error(error) => {
                assert!(
                    error.to_string().contains("changed after verification"),
                    "{error}"
                );
                break;
            }
            Event::Disconnected => bail!("Disconnected without a verification error"),
            _ => {}
        }
    }
    assert!(!target.join("album").exists());
    assert_eq!(transfer::pending(&target)?.len(), 1);
    Ok(())
}

#[test]
fn a_replaced_queued_file_never_reaches_approval_and_can_be_reselected() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path();
    let front = base.join("first.txt");
    let later = base.join("next.txt");
    fs::write(&front, b"first")?;
    fs::write(&later, b"original")?;
    let (left, right) = connected(base);
    pair(&left, &right);
    left.commands.send(Command::Send(vec![front]))?;
    right.next(|event| matches!(event, Event::Incoming { .. }).then_some(()));
    left.next(|event| matches!(event, Event::AwaitingApproval(true)).then_some(()));
    left.commands.send(Command::Send(vec![later.clone()]))?;
    let replacement = base.join("replacement");
    fs::write(&replacement, b"replaced")?;
    fs::File::open(&replacement)?.set_modified(later.metadata()?.modified()?)?;
    fs::rename(&replacement, &later)?;
    right
        .commands
        .send(Command::Approve(Some(PathBuf::new())))?;
    for peer in [&left, &right] {
        peer.next(|e| matches!(e, Event::Completed { .. }).then_some(()));
    }
    loop {
        match left.events.recv_timeout(Duration::from_secs(5))? {
            Event::Error(SessionError::SelectionChanged(path)) => {
                assert_eq!(path, later);
                break;
            }
            Event::AwaitingApproval(true) => bail!("Offered the replacement file"),
            Event::Error(error) => return Err(error.into()),
            Event::Disconnected => bail!("A changed selection closed the connection"),
            _ => {}
        }
    }
    let saved = base.join("right-output/next.txt");
    assert!(!saved.exists());
    left.commands.send(Command::Send(vec![later]))?;
    right.approve_batch();
    for peer in [&left, &right] {
        peer.next(|e| matches!(e, Event::Completed { .. }).then_some(()));
    }
    assert_eq!(fs::read(saved)?, b"replaced");
    Ok(())
}
