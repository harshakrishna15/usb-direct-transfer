//! TLS negotiation and authorization for a single cable connection.
use super::{APPROVAL_TIMEOUT, Command, Event, POLL_INTERVAL, RESPONSE_TIMEOUT, Updates, emit};
use crate::{
    SessionError, network,
    pairing::{self, Fingerprint, Identity, PairingStore},
    stream::{PeerStream, ReadWrite, read_array},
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
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;

const PROTOCOL: &[u8] = b"usb-direct-transfer/1";
const PREVIEW_PROTOCOL: &[u8] = b"usb-direct-transfer/2";
// Peers on version 3 can still pair through the prehashed version 2 protocol.
const STREAM_PROTOCOL: &[u8] = b"usb-direct-transfer/4";
pub(super) const PARALLEL_RESUME_PROTOCOL: &[u8] = b"usb-direct-transfer/5";
const DEVICE_PROTOCOL: &[u8] = b"usb-direct-transfer/6";
// Offered only on an automatically selected direct cable with no saved peer.
// Both installs have to offer this mode. Existing pins use the device protocol.
const FIRST_CABLE_PROTOCOL: &[u8] = b"usb-direct-transfer/7";
// Optional counterparts of /5, /6 and /7. Each keeps its original pairing
// rules and exchanges the USB rate inside TLS only after authorization.
pub(super) const RATE_PROTOCOL: &[u8] = b"usb-direct-transfer/8";
const DEVICE_RATE_PROTOCOL: &[u8] = b"usb-direct-transfer/9";
const FIRST_CABLE_RATE_PROTOCOL: &[u8] = b"usb-direct-transfer/10";
// The same three pairing modes with a computer name after the rate. These
// also work on Thunderbolt, which sends zero and ignores the remote rate.
pub(super) const NAME_PROTOCOL: &[u8] = b"usb-direct-transfer/11";
const DEVICE_NAME_PROTOCOL: &[u8] = b"usb-direct-transfer/12";
const FIRST_CABLE_NAME_PROTOCOL: &[u8] = b"usb-direct-transfer/13";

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
pub(super) enum Protocol {
    #[default]
    Legacy,
    Preview,
    Streaming,
    ParallelResume,
}

impl Protocol {
    pub(super) fn streaming(self) -> bool {
        matches!(self, Self::Streaming | Self::ParallelResume)
    }

    pub(super) fn allows_usb_features(self, transport: network::Transport) -> bool {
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
pub(super) enum PeerDetails {
    None,
    Rate,
    RateAndName,
}

pub(super) struct Channel {
    pub(super) stream: Box<dyn ReadWrite>,
    pub(super) binding: [u8; 10],
    pub(super) protocol: Protocol,
    pub(super) peer: Option<Fingerprint>,
    pub(super) first_cable: bool,
    pub(super) details: PeerDetails,
}

pub(super) fn secure(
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

pub(super) fn handshake(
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

pub(super) fn pairing_code(material: [u8; 10]) -> String {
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
    requests: &mpsc::Receiver<super::Request>,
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

pub(super) fn authorize(
    channel: &mut Channel,
    device: Option<(&PairingStore, Identity)>,
    requests: &mpsc::Receiver<super::Request>,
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
