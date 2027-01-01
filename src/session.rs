use crate::{
    SessionError, network,
    pairing::{self, Fingerprint, Identity, PairingStore},
    stream::{PeerStream, ReadWrite, read_array},
    transfer,
};
use anyhow::{Context, Result, bail, ensure};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, ServerConfig, ServerConnection,
    SignatureScheme, StreamOwned,
};
use serde::{Deserialize, Serialize};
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

const PROTOCOL: &[u8] = b"usb-direct-transfer/1";
const PREVIEW_PROTOCOL: &[u8] = b"usb-direct-transfer/2";
// Peers on version 3 can still pair through the prehashed version 2 protocol.
const STREAM_PROTOCOL: &[u8] = b"usb-direct-transfer/4";
const PARALLEL_RESUME_PROTOCOL: &[u8] = b"usb-direct-transfer/5";
const DEVICE_PROTOCOL: &[u8] = b"usb-direct-transfer/6";
// Offered only on an automatically selected direct cable with no saved peer.
// Both installs have to offer this mode. Existing pins use the device protocol.
const FIRST_CABLE_PROTOCOL: &[u8] = b"usb-direct-transfer/7";
// Optional counterparts of /5, /6 and /7. Each keeps its original pairing
// rules and exchanges the USB rate inside TLS only after authorization.
const RATE_PROTOCOL: &[u8] = b"usb-direct-transfer/8";
const DEVICE_RATE_PROTOCOL: &[u8] = b"usb-direct-transfer/9";
const FIRST_CABLE_RATE_PROTOCOL: &[u8] = b"usb-direct-transfer/10";
// The same three pairing modes with a computer name after the rate. These
// also work on Thunderbolt, which sends zero and ignores the remote rate.
const NAME_PROTOCOL: &[u8] = b"usb-direct-transfer/11";
const DEVICE_NAME_PROTOCOL: &[u8] = b"usb-direct-transfer/12";
const FIRST_CABLE_NAME_PROTOCOL: &[u8] = b"usb-direct-transfer/13";
const MAX_FRAME: usize = 16 * 1024 * 1024;
const MIN_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const OFFER_HEARTBEAT: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum Command {
    Confirm(bool),
    ConfirmAndRemember,
    /// Submit one batch. Sends in a paired session are offered in submission
    /// order, with a separate approval and receipt for each batch.
    Send(Vec<PathBuf>),
    Approve(Option<PathBuf>),
    Disconnect,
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
    pub commands: mpsc::Sender<Command>,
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
    let (commands, requests) = mpsc::channel();
    let (send, events) = mpsc::channel();
    let updates = Updates {
        send,
        notify: Arc::new(Mutex::new(notify)),
    };
    let control = Arc::new(ConnectionControl::default());
    let worker_control = Arc::clone(&control);
    thread::spawn(move || {
        let result = (|| {
            let (stream, client, link) =
                network::connect(&options, &worker_control.cancelled, |status| {
                    let event = match status {
                        network::ConnectStatus::Link(link) => Event::Link(link),
                        network::ConnectStatus::Detail(message) => Event::Status(message),
                        network::ConnectStatus::PortBusy(message) => {
                            Event::PairingPortBusy(message)
                        }
                    };
                    emit(&updates, event);
                })?;
            worker_control.attach(&stream)?;
            link.finish(run(
                (stream, client),
                link.details(),
                &destination,
                &requests,
                &updates,
                &worker_control.cancelled,
                store.as_ref().map(|store| (store, options.automatic())),
            ))
        })();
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

#[derive(Debug)]
struct CableCertificate(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for CableCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // Defer peer identity authorization until after TLS CertificateVerify.
        // No transfer frames are accepted until both pins or both users agree.
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 is required".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

impl ClientCertVerifier for CableCertificate {
    fn client_auth_mandatory(&self) -> bool {
        // Older peers cannot present certificates. Desktop protocols enforce both
        // certificates after negotiation and cannot use this compatibility path.
        false
    }

    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        // As on the client, rustls verifies possession of the private key
        // below, then authorize() checks the pin or requires a code match.
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        ServerCertVerifier::verify_tls12_signature(self, message, cert, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        ServerCertVerifier::verify_tls13_signature(self, message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Protocol {
    #[default]
    Legacy,
    Preview,
    Streaming,
    ParallelResume,
}

impl Protocol {
    fn streaming(self) -> bool {
        matches!(self, Self::Streaming | Self::ParallelResume)
    }

    fn allows_usb_features(self, transport: network::Transport) -> bool {
        // An older Ubuntu peer may not share the rate with macOS. The
        // transfer features still require explicit agreement by both sides.
        self == Self::ParallelResume
            && (matches!(
                transport,
                network::Transport::Usb2 | network::Transport::Usb3(_)
            ) || (cfg!(target_os = "macos") && transport == network::Transport::Usb))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerDetails {
    None,
    Rate,
    RateAndName,
}

struct Channel {
    stream: Box<dyn ReadWrite>,
    binding: [u8; 10],
    protocol: Protocol,
    peer: Option<Fingerprint>,
    first_cable: bool,
    details: PeerDetails,
}

fn secure(
    tcp: TcpStream,
    client: bool,
    identity: Option<&Identity>,
    automatic: bool,
    usb: bool,
) -> Result<Channel> {
    let mut versions = Vec::new();
    let mut support = |named: &[u8], rate: &[u8], previous: &[u8]| {
        versions.push(named.to_vec());
        if usb {
            versions.push(rate.to_vec());
        }
        versions.push(previous.to_vec());
    };
    if let Some(local) = identity {
        if automatic && local.peer.is_none() {
            support(
                FIRST_CABLE_NAME_PROTOCOL,
                FIRST_CABLE_RATE_PROTOCOL,
                FIRST_CABLE_PROTOCOL,
            );
        }
        support(DEVICE_NAME_PROTOCOL, DEVICE_RATE_PROTOCOL, DEVICE_PROTOCOL);
    }
    support(NAME_PROTOCOL, RATE_PROTOCOL, PARALLEL_RESUME_PROTOCOL);
    versions.extend([
        STREAM_PROTOCOL.to_vec(),
        PREVIEW_PROTOCOL.to_vec(),
        PROTOCOL.to_vec(),
    ]);
    handshake(tcp, client, identity, automatic, versions)
}

fn handshake(
    mut tcp: TcpStream,
    client: bool,
    identity: Option<&Identity>,
    automatic: bool,
    versions: Vec<Vec<u8>>,
) -> Result<Channel> {
    tcp.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
    tcp.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
    tcp.set_nodelay(true)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(CableCertificate(provider.signature_verification_algorithms));
    let label = b"EXPORTER-Channel-Binding";
    let negotiated = |state: &rustls::CommonState| -> Result<_> {
        let (version, details) = match state.alpn_protocol() {
            Some(FIRST_CABLE_NAME_PROTOCOL) => {
                (Some(FIRST_CABLE_PROTOCOL), PeerDetails::RateAndName)
            }
            Some(DEVICE_NAME_PROTOCOL) => (Some(DEVICE_PROTOCOL), PeerDetails::RateAndName),
            Some(NAME_PROTOCOL) => (Some(PARALLEL_RESUME_PROTOCOL), PeerDetails::RateAndName),
            Some(FIRST_CABLE_RATE_PROTOCOL) => (Some(FIRST_CABLE_PROTOCOL), PeerDetails::Rate),
            Some(DEVICE_RATE_PROTOCOL) => (Some(DEVICE_PROTOCOL), PeerDetails::Rate),
            Some(RATE_PROTOCOL) => (Some(PARALLEL_RESUME_PROTOCOL), PeerDetails::Rate),
            previous => (previous, PeerDetails::None),
        };
        let first_cable = version == Some(FIRST_CABLE_PROTOCOL);
        if first_cable || version == Some(DEVICE_PROTOCOL) {
            let local = identity.context("Device identity was not enabled")?;
            let cert = state
                .peer_certificates()
                .and_then(|chain| chain.first())
                .context("Missing computer certificate")?;
            let peer = pairing::fingerprint(cert);
            ensure!(
                peer != local.fingerprint(),
                "Both computers have the same identity. Forget this pairing and try again."
            );
            ensure!(
                !first_cable || (automatic && local.peer.is_none()),
                "Unexpected first-use pairing"
            );
            Ok((Protocol::ParallelResume, Some(peer), first_cable, details))
        } else {
            Ok((negotiated_protocol(version)?, None, false, details))
        }
    };
    let (stream, material, protocol, peer, first_cable, details);
    if client {
        let builder = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(verifier);
        let mut config = if let Some(identity) = identity {
            let (cert, key) = identity.credentials();
            builder.with_client_auth_cert(cert, key)?
        } else {
            builder.with_no_client_auth()
        };
        config.alpn_protocols = versions;
        let mut conn = ClientConnection::new(
            Arc::new(config),
            ServerName::try_from("usb-transfer.local")?,
        )?;
        conn.complete_io(&mut tcp).context("TLS handshake failed")?;
        (protocol, peer, first_cable, details) = negotiated(&conn)?;
        material = conn.export_keying_material([0; 32], label, Some(&[]))?;
        stream = Box::new(PeerStream(StreamOwned::new(conn, tcp))) as Box<dyn ReadWrite>;
    } else {
        let builder = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?;
        let (builder, (cert, key)) = match identity {
            Some(device) => (
                builder.with_client_cert_verifier(verifier),
                device.credentials(),
            ),
            None => (
                builder.with_no_client_auth(),
                Identity::generate()?.credentials(),
            ),
        };
        let mut config = builder.with_single_cert(cert, key)?;
        config.alpn_protocols = versions;
        let mut conn = ServerConnection::new(Arc::new(config))?;
        conn.complete_io(&mut tcp).context("TLS handshake failed")?;
        (protocol, peer, first_cable, details) = negotiated(&conn)?;
        material = conn.export_keying_material([0; 32], label, Some(&[]))?;
        stream = Box::new(PeerStream(StreamOwned::new(conn, tcp))) as Box<dyn ReadWrite>;
    }
    Ok(Channel {
        stream,
        binding: material[..10].try_into().unwrap(),
        protocol,
        peer,
        first_cable,
        details,
    })
}

fn negotiated_protocol(protocol: Option<&[u8]>) -> Result<Protocol> {
    match protocol {
        Some(PARALLEL_RESUME_PROTOCOL) => Ok(Protocol::ParallelResume),
        Some(STREAM_PROTOCOL) => Ok(Protocol::Streaming),
        Some(PREVIEW_PROTOCOL) => Ok(Protocol::Preview),
        Some(PROTOCOL) => Ok(Protocol::Legacy),
        _ => bail!("Incompatible transfer protocol"),
    }
}

fn pairing_code(material: [u8; 10]) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let bits = u128::from_be_bytes([
        0,
        0,
        0,
        0,
        0,
        0,
        material[0],
        material[1],
        material[2],
        material[3],
        material[4],
        material[5],
        material[6],
        material[7],
        material[8],
        material[9],
    ]);
    let mut code = String::with_capacity(19);
    for digit in (0..16).rev() {
        let value = (bits >> (digit * 5)) & 31;
        code.push(ALPHABET[value as usize] as char);
        if digit > 0 && digit % 4 == 0 {
            code.push('-');
        }
    }
    code
}

enum Consent {
    Decline,
    Once,
    Remember,
}

fn confirm(
    stream: &mut impl ReadWrite,
    requests: &mpsc::Receiver<Command>,
    updates: &Updates,
    can_remember: bool,
) -> Result<Consent> {
    let deadline = Instant::now() + APPROVAL_TIMEOUT;
    let mut local = 0;
    loop {
        match requests.try_recv() {
            Ok(Command::Confirm(true)) => local = 1,
            Ok(Command::Confirm(false)) => local = 2,
            Ok(Command::ConfirmAndRemember) if can_remember => local = 3,
            Ok(Command::Disconnect) | Err(mpsc::TryRecvError::Disconnected) => {
                return Ok(Consent::Decline);
            }
            Ok(_) => emit(
                updates,
                Event::Error(SessionError::Other(
                    "Confirm the pairing code first.".into(),
                )),
            ),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            local = 2;
        }
        stream.write_all(&[local])?;
        stream.flush()?;
        let peer = read_array::<1>(stream)?;
        ensure!(
            peer[0] <= 2 || (can_remember && peer[0] == 3),
            "Invalid pairing response"
        );
        match (local, peer[0]) {
            (2, _) => return Ok(Consent::Decline),
            (_, 2) => bail!("The other computer declined or timed out while pairing."),
            (3, 3) => return Ok(Consent::Remember),
            (1 | 3, 1 | 3) => return Ok(Consent::Once),
            _ => thread::sleep(POLL_INTERVAL),
        }
    }
}

fn both(stream: &mut impl ReadWrite, local: bool) -> Result<bool> {
    stream.write_all(&[u8::from(local)])?;
    stream.flush()?;
    let peer = read_array::<1>(stream)?;
    ensure!(peer[0] <= 1, "Invalid computer recognition response");
    Ok(local && peer[0] == 1)
}

fn authorize(
    channel: &mut Channel,
    device: Option<(&PairingStore, Identity)>,
    requests: &mpsc::Receiver<Command>,
    updates: &Updates,
    cancelled: &AtomicBool,
) -> Result<bool> {
    let stream = &mut channel.stream;
    let Some(peer) = channel.peer else {
        // A previous app or the CLI always goes through the original code check.
        emit(updates, Event::PairCode(pairing_code(channel.binding)));
        return Ok(matches!(
            confirm(stream, requests, updates, false)?,
            Consent::Once
        ));
    };
    let (store, identity) = device.context("Missing local identity")?;
    if channel.first_cable {
        // Trust on first use on the physical cable. Both TLS CertificateVerify
        // signatures have been checked. Confirm that both peers saw each other's
        // certificate before atomically pinning either end. No file offer or
        // name can be exchanged until both saves succeed.
        ensure!(
            identity.peer.is_none(),
            "This computer already has a saved pairing"
        );
        stream.write_all(&peer)?;
        stream.flush()?;
        let seen = read_array::<32>(stream)?;
        ensure!(
            seen == identity.fingerprint(),
            "The other app saw a different cable identity"
        );
        ensure!(!cancelled.load(Ordering::Relaxed), "Connection canceled");
        let saved = store.remember(identity, peer);
        let confirmed = both(stream, saved.is_ok())?;
        saved.context("Could not save the new cable pairing")?;
        emit(updates, Event::Remembered);
        ensure!(
            confirmed,
            "The other computer could not save the pairing. Check its settings and reconnect."
        );
        return Ok(true);
    }
    if both(stream, identity.peer == Some(peer))? {
        emit(updates, Event::Remembered);
        return Ok(true);
    }
    emit(
        updates,
        Event::PairDevice {
            code: pairing_code(channel.binding),
            replacing: identity.peer.is_some() && identity.peer != Some(peer),
        },
    );
    match confirm(stream, requests, updates, true)? {
        Consent::Decline => return Ok(false),
        Consent::Once => {}
        Consent::Remember => {
            ensure!(!cancelled.load(Ordering::Relaxed), "Pairing canceled");
            let saved = store.remember(identity, peer);
            if saved.is_ok() {
                emit(updates, Event::Remembered);
            }
            if !both(stream, saved.is_ok())? {
                let reason = match saved {
                    Err(error) => format!("Could not save this pairing. {error}"),
                    Ok(()) => "The other computer could not save this pairing.".to_owned(),
                };
                emit(
                    updates,
                    Event::Error(SessionError::Other(format!(
                        "{reason} Compare codes again next time."
                    ))),
                );
            }
        }
    }
    Ok(true)
}

#[derive(Serialize, Deserialize)]
enum Frame<Batch = Manifest, Report = Summary> {
    Idle,
    Preview(OfferPreview),
    Offer(Batch),
    Waiting,
    SaveFolder(String),
    Accept,
    AcceptDeflate1M,
    AcceptReuse1M,
    AcceptPrehashed,
    Decline,
    Receipt(Report),
    ReceiptConfirmed,
}

struct FrameBuffer(Vec<u8>);

impl Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_FRAME + 4 - self.0.len() {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "Transfer metadata exceeds the 16 MiB batch limit. Try a smaller batch.",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_frame(frame: impl Serialize) -> Result<Vec<u8>> {
    let mut encoded = FrameBuffer(vec![0; 4]);
    serde_json::to_writer(&mut encoded, &frame)?;
    let size = (encoded.0.len() - 4) as u32;
    encoded.0[..4].copy_from_slice(&size.to_be_bytes());
    Ok(encoded.0)
}

fn frame_too_large(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<serde_json::Error>()
        .and_then(serde_json::Error::io_error_kind)
        == Some(io::ErrorKind::FileTooLarge)
}

fn write_frame(stream: &mut impl Write, frame: Frame) -> Result<()> {
    stream.write_all(&encode_frame(frame)?)?;
    stream.flush()?;
    Ok(())
}

fn write_receipt(stream: &mut impl Write, summary: &Summary) -> Result<()> {
    let encoded = match encode_frame(Frame::<Manifest, _>::Receipt(summary)) {
        Err(error) if frame_too_large(&error) => {
            let renamed = receipt_excerpt(&summary.renamed);
            let skipped = receipt_excerpt(&summary.skipped);
            encode_frame(Frame::<Manifest>::Receipt(Summary {
                additional_renamed: summary.renamed.len() - renamed.len(),
                additional_skipped: summary.skipped.len() - skipped.len(),
                reused_bytes: summary.reused_bytes,
                renamed,
                skipped,
            }))
        }
        result => result,
    }?;
    stream.write_all(&encoded)?;
    stream.flush()?;
    Ok(())
}

fn receipt_excerpt(details: &[String]) -> Vec<String> {
    // Split the frame budget between the two lists. Allow up to six bytes
    // of JSON escaping per byte of text, plus quotes and a comma per item.
    let mut remaining = (MAX_FRAME - 1024) / 2;
    details
        .iter()
        .filter(|line| {
            let size = line.len().saturating_mul(6).saturating_add(3);
            if let Some(left) = remaining.checked_sub(size) {
                remaining = left;
                true
            } else {
                false
            }
        })
        .cloned()
        .collect()
}

fn read_frame(stream: &mut impl Read) -> Result<Frame> {
    let prefix =
        read_array(stream).context("Cable session ended or the peer stopped responding")?;
    let size = u32::from_be_bytes(prefix) as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&size),
        "Invalid transfer frame size"
    );
    let mut payload = vec![0; size];
    stream.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).context("Invalid transfer frame")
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
    requests: &mpsc::Receiver<Command>,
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
    waiting: VecDeque<Vec<PathBuf>>,
    pending: Option<mpsc::Receiver<Result<OutgoingOffer>>>,
    cancelled: Arc<AtomicBool>,
    protocol: Protocol,
    usb_transport: Option<network::Transport>,
    share_locations: bool,
}

impl Preparation {
    fn queue(&mut self, paths: Vec<PathBuf>, updates: &Updates) {
        self.waiting.push_back(paths);
        self.start_next(updates);
    }

    fn start_next(&mut self, updates: &Updates) {
        // Keep only paths for later batches. A slow scan or an incoming
        // approval prompt must not discard subsequent send commands.
        if self.pending.is_some() {
            return;
        }
        let Some(paths) = self.waiting.pop_front() else {
            return;
        };
        let (ready, prepared) = mpsc::channel();
        self.cancelled = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&self.cancelled);
        let protocol = self.protocol;
        let usb_transport = self.usb_transport;
        let share_locations = self.share_locations;
        self.pending = Some(prepared);
        emit(updates, Event::Status("Preparing files…".into()));
        let updates = updates.clone();
        thread::spawn(move || {
            let mut report = preparation_progress(&updates, false);
            let mut deferred = None;
            let offer = (|| {
                let mut batch = transfer::scan_batch(&paths, &cancelled, |files, bytes| {
                    report(PreparationProgress::Scanning { files, bytes });
                })?;
                if protocol.streaming() && batch.bytes >= MIN_PREVIEW_BYTES {
                    batch.enable_streaming(&paths)?;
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
    requests: &mpsc::Receiver<Command>,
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
mod tests {
    use super::*;
    use std::fs;
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, Sender};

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
        commands: Sender<Command>,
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
        let (commands, requests) = mpsc::channel();
        let (send, events) = mpsc::channel();
        let updates = Updates {
            send,
            notify: Arc::new(Mutex::new(|| {})),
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
    mod desktop {
        use super::*;

        fn open(
            base: &Path,
            left: Option<&PairingStore>,
            right: Option<&PairingStore>,
        ) -> (Endpoint, Endpoint) {
            let (a, b) = loopback();
            let output = base.join("output");
            fs::create_dir_all(&output).unwrap();
            (
                endpoint_with_store(a, true, output.clone(), left.cloned().map(|s| (s, false))),
                endpoint_with_store(b, false, output, right.cloned().map(|s| (s, false))),
            )
        }

        fn cable(
            base: &Path,
            a: &PairingStore,
            b: &PairingStore,
            auto: [bool; 2],
        ) -> (Endpoint, Endpoint) {
            let (left, right) = loopback();
            let out = base.join("received");
            fs::create_dir_all(&out).unwrap();
            (
                endpoint_with_store(left, true, out.clone(), Some((a.clone(), auto[0]))),
                endpoint_with_store(right, false, out, Some((b.clone(), auto[1]))),
            )
        }

        #[test]
        fn new_direct_desktops_pair_without_prompts_and_keep_transfers_opt_in() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path();
            let a = PairingStore::new(base.join("a"));
            let b = PairingStore::new(base.join("b"));
            {
                let (left, right) = cable(base, &a, &b, [true, true]);
                known(&left);
                known(&right);
                assert!(a.remembered()? && b.remembered()?);
                let file = base.join("only-if-accepted.txt");
                fs::write(&file, b"local")?;
                left.commands.send(Command::Send(vec![file]))?;
                right.next(|e| matches!(e, Event::Incoming { .. }).then_some(()));
                right.commands.send(Command::Approve(None))?;
                right
                    .next(|e| matches!(e, Event::IncomingClosed { accepted: false }).then_some(()));
                assert!(!base.join("received/only-if-accepted.txt").exists());
            }
            let (left, right) = cable(base, &b, &a, [true, true]);
            known(&left);
            known(&right);
            Ok(())
        }

        #[test]
        fn desktop_routes_and_folder_sizes_match_the_approved_transfer() -> Result<()> {
            use crate::ItemSize;
            let tmp = tempfile::tempdir()?;
            let base = tmp.path().canonicalize()?;
            // A custom temporary directory can be under the user's home.
            // Only paths shared with the other computer then use "~".
            let displayed = std::env::home_dir()
                .and_then(|home| base.strip_prefix(home).ok())
                .map(|relative| Path::new("~").join(relative))
                .unwrap_or_else(|| base.clone());
            let a = PairingStore::new(base.join("a"));
            let b = PairingStore::new(base.join("b"));
            let (left, right) = cable(&base, &a, &b, [true, true]);
            known(&left);
            known(&right);
            let folder = base.join("source/Trip");
            let note = base.join("Notes.txt");
            fs::create_dir_all(folder.join("Clips"))?;
            fs::write(folder.join("first.png"), [1; 36])?;
            fs::write(folder.join("Clips/video.mp4"), [2; 64])?;
            fs::write(&note, b"notes")?;
            let save = base.join("chosen");
            fs::create_dir(&save)?;
            left.commands.send(Command::Send(vec![folder, note]))?;
            let (offered, bytes) = right.next(|event| match event {
                Event::Incoming { items, bytes } => Some((items, bytes)),
                _ => None,
            });
            assert_eq!(bytes, 105);
            assert_eq!(offered.len(), 2);
            assert_eq!(
                offered[0].parent.as_deref(),
                displayed.join("source").to_str()
            );
            assert_eq!(offered[0].name, "Trip");
            assert_eq!(
                offered[0].size,
                Some(ItemSize::Folder {
                    files: 2,
                    bytes: 100
                })
            );
            assert_eq!(offered[1].parent.as_deref(), displayed.to_str());
            assert_eq!(offered[1].size, Some(ItemSize::File(5)));
            assert!(!save.join("Trip").exists());
            right.commands.send(Command::Approve(Some(save.clone())))?;
            let (items, destination) = left.next(|event| match event {
                Event::Sending {
                    items,
                    bytes: 105,
                    destination,
                } => Some((items, destination)),
                _ => None,
            });
            assert_eq!(destination.as_deref(), displayed.join("chosen").to_str());
            assert_eq!(items[0].size, offered[0].size);
            assert_eq!(items[0].parent.as_deref(), base.join("source").to_str());
            assert_eq!(items[1].parent.as_deref(), base.to_str());
            for (peer, inbound) in [(&left, false), (&right, true)] {
                let current = peer.next(|event| match event {
                    Event::Progress {
                        receiving,
                        done: 105,
                        total: 105,
                        file: Some(file),
                        ..
                    } if inbound == receiving => Some(file),
                    Event::Completed { .. } => panic!("Missing final file sample"),
                    _ => None,
                });
                assert_eq!((current.root, current.number, current.count), (1, 3, 3));
                assert_eq!(current.path, "Notes.txt");
                assert_eq!((current.done, current.total), (5, 5));
                peer.next(|event| matches!(event, Event::Completed { .. }).then_some(()));
            }
            assert_eq!(fs::read(save.join("Trip/Clips/video.mp4"))?, [2; 64]);
            assert_eq!(fs::read(save.join("Notes.txt"))?, b"notes");
            Ok(())
        }

        #[test]
        fn first_cable_is_mutual_and_never_replaces_a_saved_computer() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path();
            let a = PairingStore::new(base.join("a"));
            let b = PairingStore::new(base.join("b"));
            let c = PairingStore::new(base.join("c"));
            for auto in [[true, false], [false, true]] {
                let (left, right) = cable(base, &a, &b, auto);
                assert_eq!(code(&left, false), code(&right, false));
                assert!(!a.remembered()? && !b.remembered()?);
            }
            {
                let (left, right) = cable(base, &a, &b, [true, true]);
                known(&left);
                known(&right);
            }
            for reversed in [false, true] {
                let (left, right) = if reversed {
                    cable(base, &c, &a, [true, true])
                } else {
                    cable(base, &a, &c, [true, true])
                };
                assert_eq!(code(&left, !reversed), code(&right, reversed));
                assert!(!c.remembered()?);
            }
            let (left, right) = cable(base, &a, &b, [true, true]);
            known(&left);
            known(&right);
            Ok(())
        }

        fn next(peer: &Endpoint) -> Event {
            peer.events.recv_timeout(Duration::from_secs(6)).unwrap()
        }

        fn code(peer: &Endpoint, old: bool) -> String {
            match next(peer) {
                Event::PairDevice { code, replacing } => {
                    assert_eq!(replacing, old);
                    code
                }
                event => panic!("Expected a fresh code, got {event:?}"),
            }
        }

        fn known(peer: &Endpoint) {
            assert!(matches!(next(peer), Event::Remembered));
            assert!(matches!(next(peer), Event::Paired { .. }));
        }

        fn remember(base: &Path, a: &PairingStore, b: &PairingStore) -> Result<()> {
            let (left, right) = open(base, Some(a), Some(b));
            assert_eq!(code(&left, false), code(&right, false));
            left.commands.send(Command::ConfirmAndRemember)?;
            assert!(
                left.events
                    .recv_timeout(Duration::from_millis(220))
                    .is_err()
            );
            assert!(!a.remembered()? && !b.remembered()?);
            right.commands.send(Command::ConfirmAndRemember)?;
            known(&left);
            known(&right);
            Ok(())
        }

        #[test]
        fn one_match_survives_restart_and_role_reversal_but_files_still_need_consent() -> Result<()>
        {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path();
            let store = |name| PairingStore::new(base.join(name));
            remember(base, &store("Mac"), &store("Ubuntu"))?;
            let (ubuntu, mac) = open(base, Some(&store("Ubuntu")), Some(&store("Mac")));
            known(&mac);
            known(&ubuntu);
            let file = base.join("example.txt");
            fs::write(&file, b"only by request")?;
            for (sender, receiver) in [(&mac, &ubuntu), (&ubuntu, &mac)] {
                sender.commands.send(Command::Send(vec![file.clone()]))?;
                receiver.next(|event| matches!(event, Event::Incoming { .. }).then_some(()));
                let dest = base.join("output/example.txt");
                assert!(!dest.exists());
                receiver
                    .commands
                    .send(Command::Approve(Some(base.join("output"))))?;
                receiver.next(|event| {
                    matches!(
                        event,
                        Event::Completed {
                            receiving: true,
                            ..
                        }
                    )
                    .then_some(())
                });
                sender.next(|event| {
                    matches!(
                        event,
                        Event::Completed {
                            receiving: false,
                            ..
                        }
                    )
                    .then_some(())
                });
                assert_eq!(fs::read(&dest)?, b"only by request");
                fs::remove_file(dest)?;
            }
            Ok(())
        }

        #[test]
        fn forgetting_on_either_side_requires_both_codes_again() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path();
            let a = PairingStore::new(base.join("a"));
            let b = PairingStore::new(base.join("b"));
            remember(base, &a, &b)?;
            a.forget()?;
            let (left, right) = open(base, Some(&a), Some(&b));
            assert_eq!(code(&left, false), code(&right, true));
            left.commands.send(Command::ConfirmAndRemember)?;
            right.commands.send(Command::Confirm(false))?;
            assert!(matches!(next(&right), Event::Disconnected));
            assert!(!a.remembered()? && b.remembered()?);
            Ok(())
        }

        #[test]
        fn different_peer_does_not_replace_an_existing_pair_without_both_choices() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path();
            let a = PairingStore::new(base.join("a"));
            let b = PairingStore::new(base.join("b"));
            let c = PairingStore::new(base.join("c"));
            remember(base, &a, &b)?;
            {
                let (left, right) = open(base, Some(&a), Some(&c));
                assert_eq!(code(&left, true), code(&right, false));
                left.commands.send(Command::Confirm(true))?;
                right.commands.send(Command::ConfirmAndRemember)?;
                assert!(matches!(next(&left), Event::Paired { .. }));
                assert!(matches!(next(&right), Event::Paired { .. }));
            }
            assert!(!c.remembered()?);
            let (left, right) = open(base, Some(&a), Some(&b));
            known(&left);
            known(&right);
            Ok(())
        }

        #[test]
        fn one_sided_recognition_is_never_enough() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path();
            let a = PairingStore::new(base.join("a"));
            let b = PairingStore::new(base.join("b"));
            let c = PairingStore::new(base.join("c"));
            remember(base, &a, &b)?;
            {
                let (left, right) = open(base, Some(&a), Some(&c));
                assert_eq!(code(&left, true), code(&right, false));
                left.commands.send(Command::ConfirmAndRemember)?;
                right.commands.send(Command::ConfirmAndRemember)?;
                known(&left);
                known(&right);
            }
            let (left, right) = open(base, Some(&a), Some(&b));
            assert_eq!(code(&left, true), code(&right, false));
            Ok(())
        }

        #[test]
        fn an_older_peer_still_requires_the_original_code_in_either_role() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path();
            let a = PairingStore::new(base.join("a"));
            for (client, server) in [(None, Some(&a)), (Some(&a), None)] {
                let (left, right) = open(base, client, server);
                pair(&left, &right);
            }
            assert!(!a.remembered()?);
            Ok(())
        }

        #[test]
        fn copied_identity_does_not_pair_with_itself() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let base = tmp.path();
            let a = PairingStore::new(base.join("a"));
            let b = PairingStore::new(base.join("b"));
            remember(base, &a, &b)?;
            let (left, right) = open(base, Some(&a), Some(&a));
            for peer in [&left, &right] {
                assert!(matches!(next(peer), Event::Error(_)));
            }
            Ok(())
        }
    }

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
            for (client_usb, server_usb) in
                [(true, true), (true, false), (false, true), (false, false)]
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
            let mut batch =
                transfer::prepare(std::slice::from_ref(&source), &AtomicBool::new(false))?;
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
    mod reuse {
        use super::*;
        use std::os::unix::fs::{FileExt, MetadataExt};

        const MIB: u64 = 1 << 20;

        fn receipt(peer: &Endpoint) -> Summary {
            peer.next(|event| match event {
                Event::Completed { summary, .. } => Some(summary),
                _ => None,
            })
        }

        fn transfer(left: &Endpoint, right: &Endpoint, path: &Path, reused: u64) -> Result<()> {
            left.commands.send(Command::Send(vec![path.to_owned()]))?;
            right.approve_batch();
            for peer in [right, left] {
                assert_eq!(receipt(peer).reused_bytes, reused);
            }
            Ok(())
        }

        #[test]
        fn paired_usb_peers_share_the_rate_and_reuse_files_in_both_directions() -> Result<()> {
            use network::{LinkStatus, Transport::*, Usb3Speed::*};
            for (client_knows, rate) in [
                (true, Usb2),
                (false, Usb3(Gbps5)),
                (true, Usb3(Gbps10)),
                (false, Usb3(Gbps20)),
            ] {
                let temp = tempfile::tempdir()?;
                let root = temp.path();
                let known = root.join("known");
                let unknown = root.join("unknown");
                fs::create_dir(&known)?;
                fs::create_dir(&unknown)?;
                let (a, b) = loopback();
                let (a, b) = if client_knows { (a, b) } else { (b, a) };
                let left = endpoint_on(a, client_knows, known.clone(), None, (rate, "usb0"));
                let right = endpoint_on(b, !client_knows, unknown.clone(), None, (Usb, "en3"));
                let code = |event| match event {
                    Event::PairCode(code) => Some(code),
                    _ => None,
                };
                assert_eq!(left.next(code), right.next(code));
                left.commands.send(Command::Confirm(true))?;
                right.commands.send(Command::Confirm(true))?;
                let detected = right.next(|event| match event {
                    Event::Link(LinkStatus::Using(kind, name)) => Some((kind, name)),
                    Event::Paired { .. } => panic!("Paired before sharing the USB rate"),
                    _ => None,
                });
                assert_eq!(detected, (rate, "en3".to_owned()));
                for peer in [&left, &right] {
                    peer.next(|event| matches!(event, Event::Paired { .. }).then_some(()));
                }
                let file = root.join("sample.bin");
                let data = vec![0x8c; (5 * MIB + 19) as usize];
                fs::write(&file, &data)?;
                for (sender, receiver, dir) in [(&left, &right, unknown), (&right, &left, known)] {
                    transfer(sender, receiver, &file, 0)?;
                    transfer(sender, receiver, &file, data.len() as u64)?;
                    assert_eq!(fs::read(dir.join("sample.bin"))?, data);
                }
            }
            Ok(())
        }

        #[test]
        fn identical_files_keep_metadata_and_changed_files_get_a_copy() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let (left, right) = connected(root);
            pair(&left, &right);
            let output = root.join("right-output");
            // Exercise a prehashed file and a streaming file across a 64-block boundary.
            for (name, blocks) in [("clip.mp4", 5), ("movie.mov", 70)] {
                let src = root.join(name);
                let dst = output.join(name);
                let copy = output.join(name.replace('.', " (2)."));
                let size = blocks * MIB + 13;
                let original = fs::File::create(&src)?;
                original.set_len(size)?;
                original.write_all_at(b"video", 3 * MIB)?;
                original.write_all_at(b"tail", size - 4)?;
                fs::copy(&src, &dst)?;
                fs::File::open(&dst)?
                    .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(12_345))?;
                let before = fs::metadata(&dst)?;
                let source_time = original.metadata()?.modified()?;
                transfer(&left, &right, &src, size)?;
                assert!(!copy.exists());
                let after = fs::metadata(&dst)?;
                assert_eq!(after.ino(), before.ino());
                assert_eq!(after.modified()?, before.modified()?);

                let previous = fs::OpenOptions::new().write(true).open(&dst)?;
                for offset in [0, (blocks - 1) * MIB + 1, size - 1] {
                    previous.write_all_at(b"X", offset)?;
                }
                let untouched = fs::read(&dst)?;
                let prior_time = previous.metadata()?.modified()?;
                transfer(&left, &right, &src, (blocks - 2) * MIB)?;
                assert!(fs::read(&copy)? == fs::read(&src)?);
                assert_eq!(original.metadata()?.modified()?, source_time);
                assert!(fs::read(&dst)? == untouched);
                assert_eq!(fs::metadata(&dst)?.modified()?, prior_time);
                assert!(transfer::pending(&output)?.is_empty());
            }
            Ok(())
        }

        #[test]
        fn file_length_changes_reuse_only_complete_matching_ranges() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let (left, right) = connected(root);
            pair(&left, &right);
            let output = root.join("right-output");
            for (name, incoming, existing, reused) in [
                ("longer", 5 * MIB + 9, 3 * MIB + 1, 3 * MIB),
                ("shorter", 2 * MIB + 7, 6 * MIB, 2 * MIB + 7),
            ] {
                let src = root.join(name);
                let dst = output.join(name);
                fs::File::create(&src)?.set_len(incoming)?;
                fs::File::create(&dst)?.set_len(existing)?;
                transfer(&left, &right, &src, reused)?;
                assert_eq!(fs::metadata(&dst)?.len(), existing);
                assert_eq!(fs::metadata(&src)?.len(), incoming);
                assert!(fs::read(output.join(format!("{name} (2)")))? == fs::read(src)?);
            }
            Ok(())
        }

        #[test]
        fn duplicate_folder_and_changed_tree_keep_separate_files() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let (left, right) = connected(root);
            pair(&left, &right);
            let folder = root.join("Movies");
            let output = root.join("right-output");
            let saved = output.join("Movies");
            let new = output.join("Movies (2)");
            let bytes = 33 * MIB;
            let captions = 130_u64;
            for directory in [&folder, &saved] {
                fs::create_dir_all(directory.join("Season/empty"))?;
                fs::File::create(directory.join("Season/video.mkv"))?.set_len(bytes)?;
                fs::write(directory.join("zero"), [])?;
                fs::write(directory.join("notes"), b"abc")?;
                for n in 0..captions {
                    fs::write(directory.join(format!("{n:03}.srt")), n.to_be_bytes())?;
                }
            }
            transfer(&left, &right, &folder, bytes + 8 * captions + 3)?;
            assert!(!new.exists());
            fs::write(folder.join("notes"), b"new")?;
            fs::write(folder.join("Season/new"), b"added")?;
            transfer(&left, &right, &folder, bytes + 8 * captions)?;
            assert!(new.join("Season/empty").is_dir());
            assert!(
                fs::read(new.join("Season/video.mkv"))?
                    == fs::read(saved.join("Season/video.mkv"))?
            );
            assert_eq!(fs::read(new.join("notes"))?, b"new");
            assert_eq!(fs::read(new.join("129.srt"))?, 129u64.to_be_bytes());
            assert_eq!(fs::read(new.join("Season/new"))?, b"added");
            assert_eq!(fs::read(saved.join("notes"))?, b"abc");
            assert!(!saved.join("Season/new").exists());
            Ok(())
        }

        #[test]
        fn extra_local_entries_keep_an_otherwise_identical_folder_separate() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let (left, right) = connected(root);
            pair(&left, &right);
            let src = root.join("Clips");
            let saved = root.join("right-output/Clips");
            let copy = root.join("right-output/Clips (2)");
            for directory in [&src, &saved] {
                fs::create_dir(directory)?;
                fs::File::create(directory.join("video.mp4"))?.set_len(3 * MIB)?;
                fs::write(directory.join("info"), b"title")?;
            }
            fs::write(saved.join("extra"), b"keep")?;
            transfer(&left, &right, &src, 3 * MIB + 5)?;
            assert_eq!(fs::read(saved.join("extra"))?, b"keep");
            assert!(!copy.join("extra").exists());
            assert_eq!(fs::read(copy.join("info"))?, b"title");
            assert_eq!(fs::metadata(copy.join("video.mp4"))?.len(), 3 * MIB);
            Ok(())
        }

        #[test]
        fn retry_combines_a_verified_prefix_with_matching_later_blocks() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let output = root.join("right-output");
            fs::create_dir(&output)?;
            let src = root.join("video.mkv");
            let dst = output.join("video.mkv");
            let size = 65 * MIB + 17;
            fs::File::create(&src)?.set_len(size)?;
            let previous = fs::File::create(&dst)?;
            previous.set_len(size)?;
            previous.write_all_at(b"different", 60 * MIB)?;
            let paths = std::slice::from_ref(&src);
            let mut batch = transfer::scan_batch(paths, &AtomicBool::new(false), |_, _| {})?;
            batch.enable_streaming(paths)?;
            batch.manifest.offer_compression();
            batch.manifest.reuse_1m = true;
            receive_until_canceled(&batch, &output, |done, _| done >= 40 * MIB)?;
            let pending = transfer::pending(&output)?;
            assert_eq!(pending.len(), 1);
            let partial = output
                .join(".usb-direct-transfer")
                .join(&pending[0].id)
                .join(".resume-0");
            fs::OpenOptions::new()
                .write(true)
                .open(partial)?
                .write_all_at(b"bad", 17 * MIB)?;
            // Resume with a faster connection. The generic peer learns the
            // new rate during pairing without changing the staging key.
            let (client, server) = loopback();
            let left = endpoint_on(
                client,
                true,
                root.to_owned(),
                None,
                (network::Transport::Usb, "en3"),
            );
            let right = endpoint_on(
                server,
                false,
                output.clone(),
                None,
                (network::Transport::Usb3(network::Usb3Speed::Gbps10), "usb0"),
            );
            pair(&left, &right);
            left.commands.send(Command::Send(vec![src.clone()]))?;
            right.approve_batch();
            let first = right.next(|event| match event {
                Event::Progress {
                    receiving: true,
                    done,
                    ..
                } => Some(done),
                _ => None,
            });
            assert_eq!(first, 16 * MIB);
            for peer in [&right, &left] {
                assert_eq!(receipt(peer).reused_bytes, size - first - MIB);
            }
            assert!(fs::read(output.join("video (2).mkv"))? == fs::read(&src)?);
            assert!(fs::read(&dst)? != fs::read(&src)?);
            assert!(transfer::pending(&output)?.is_empty());
            Ok(())
        }

        #[test]
        #[ignore = "assembles and verifies 4 GiB from sparse originals"]
        fn changed_block_and_local_tail_above_four_gib() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let (left, right) = connected(root);
            pair(&left, &right);
            let output = root.join("right-output");
            let src = root.join("large.bin");
            let dst = output.join("large.bin");
            let boundary = 4_u64 << 30;
            let size = boundary + MIB + 9;
            for path in [&src, &dst] {
                let file = fs::File::create(path)?;
                file.set_len(size)?;
                file.write_all_at(b"unchanged", size - 9)?;
            }
            fs::OpenOptions::new()
                .write(true)
                .open(&src)?
                .write_all_at(b"new", boundary + 45)?;
            transfer(&left, &right, &src, size - MIB)?;
            let result = fs::File::open(output.join("large (2).bin"))?;
            assert_eq!(result.metadata()?.len(), size);
            let mut changed = [0; 3];
            result.read_exact_at(&mut changed, boundary + 45)?;
            assert_eq!(&changed, b"new");
            fs::File::open(dst)?.read_exact_at(&mut changed, boundary + 45)?;
            assert_eq!(changed, [0; 3]);
            let mut tail = [0; 9];
            result.read_exact_at(&mut tail, size - 9)?;
            assert_eq!(&tail, b"unchanged");
            assert!(transfer::pending(&output)?.is_empty());
            Ok(())
        }
    }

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
}
