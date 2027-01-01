use crate::stream::read_array;
use anyhow::{Context, Result, bail, ensure};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::{
    io::{self, Read, Write},
    net::{
        IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV6, TcpListener, TcpStream,
        UdpSocket,
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

mod adapters;
#[cfg(target_os = "linux")]
#[path = "../usb-ncm/src/safety.rs"]
pub(crate) mod safety;
mod setup;
#[path = "../usb-ncm/src/speed.rs"]
mod speed;
#[cfg(target_os = "linux")]
mod usb_helper;
#[path = "../usb-ncm/src/wire.rs"]
mod wire;

#[cfg(target_os = "linux")]
use adapters::linux_direct_peers;
use adapters::{link_checker, scan};
pub use setup::LinkStatus;
pub use speed::Usb3Speed;
use wire::{BENCH_DISCOVERY, DISCOVERY, DISCOVERY_V6};
pub use wire::{CABLE_GUIDANCE, DISCOVERY_PORT, MAC_USB_PRODUCT_IDS, SESSION_PORT};
const DISCOVERY_V4: Ipv4Addr = Ipv4Addr::new(239, 255, 77, 77);
const AUTOMATIC: &[u8; 8] = b"UDT1AUTO";
const MANUAL: &[u8; 8] = b"UDT1PAIR";
const DIRECT: &[u8; 8] = b"UDT1LINK";
const BENCH_AUTOMATIC: &[u8; 8] = b"UDB1AUTO";
const BENCH_MANUAL: &[u8; 8] = b"UDB1PAIR";
const BENCH_DIRECT: &[u8; 8] = b"UDB1LINK";
const PROBE: &[u8; 8] = b"UDT1PING";
const ACCEPTED: &[u8; 8] = b"UDT1OKAY";
const DIRECT_CONFIRMED: &[u8; 8] = b"UDT1RDY!";
const CONNECT_WAIT: Duration = Duration::from_millis(450);
const PREFACE_WAIT: Duration = Duration::from_secs(2);
const PORT_RETRY_DELAY: Duration = Duration::from_millis(200);
#[cfg(target_os = "linux")]
const DIRECT_RETRY_DELAY: Duration = Duration::from_secs(2);
type NodeId = [u8; 16];

#[derive(Clone, Copy)]
enum Mode {
    Pair,
    Benchmark,
}

impl Mode {
    fn discovery(self) -> &'static [u8; 8] {
        match self {
            Self::Pair => DISCOVERY,
            Self::Benchmark => BENCH_DISCOVERY,
        }
    }

    fn automatic(self) -> &'static [u8; 8] {
        match self {
            Self::Pair => AUTOMATIC,
            Self::Benchmark => BENCH_AUTOMATIC,
        }
    }

    fn manual(self) -> &'static [u8; 8] {
        match self {
            Self::Pair => MANUAL,
            Self::Benchmark => BENCH_MANUAL,
        }
    }

    fn direct(self) -> &'static [u8; 8] {
        match self {
            Self::Pair => DIRECT,
            Self::Benchmark => BENCH_DIRECT,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub interface: Option<String>,
    pub peer: Option<String>,
}

impl Options {
    pub fn automatic(&self) -> bool {
        [self.interface.as_deref(), self.peer.as_deref()]
            .into_iter()
            .flatten()
            .all(|s| s.trim().is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Thunderbolt,
    Usb2,
    Usb3(Usb3Speed),
    Usb,
}

impl Transport {
    pub fn label(self) -> &'static str {
        match self {
            Self::Thunderbolt => "Thunderbolt/USB4",
            Self::Usb2 => "USB 2",
            Self::Usb3(Usb3Speed::Gbps5) => "USB 3 (5 Gbps)",
            Self::Usb3(Usb3Speed::Gbps10) => "USB 3 (10 Gbps)",
            Self::Usb3(Usb3Speed::Gbps20) => "USB 3 (20 Gbps)",
            Self::Usb => "USB",
        }
    }

    #[cfg(any(target_os = "linux", all(test, unix)))]
    pub(crate) fn usb(speed: &str) -> Self {
        Self::usb_rate(speed.trim().parse().unwrap_or_default())
    }

    pub(crate) fn usb_rate(mbps: u16) -> Self {
        if mbps == 480 {
            Self::Usb2
        } else {
            Usb3Speed::from_mbps(mbps).map_or(Self::Usb, Self::Usb3)
        }
    }

    pub(crate) fn usb_mbps(self) -> u16 {
        match self {
            Self::Usb2 => 480,
            Self::Usb3(rate) => rate as u16,
            Self::Usb | Self::Thunderbolt => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub transport: Transport,
    pub address: String,
    pub status: String,
    pub up: bool,
    pub ready: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Address {
    ip: IpAddr,
    prefix: u8,
    index: u32,
}

impl Address {
    fn socket(self, port: u16) -> SocketAddr {
        self.peer_socket(self.ip, port)
    }

    fn peer_socket(self, ip: IpAddr, port: u16) -> SocketAddr {
        match ip {
            IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                SocketAddrV6::new(ip, port, 0, self.index).into()
            }
            _ => SocketAddr::new(ip, port),
        }
    }

    fn directly_reaches(self, peer: IpAddr) -> bool {
        if !usable(peer) || self.ip == peer {
            return false;
        }
        match (self.ip, peer) {
            (IpAddr::V4(local), IpAddr::V4(peer)) if (1..=31).contains(&self.prefix) => {
                let mask = u32::MAX << (32 - self.prefix);
                let host = u32::from(peer) & !mask;
                (self.prefix == 31 || (host != 0 && host != !mask))
                    && u32::from(local) & mask == u32::from(peer) & mask
            }
            (IpAddr::V6(local), IpAddr::V6(peer)) if (1..=127).contains(&self.prefix) => {
                let mask = u128::MAX << (128 - self.prefix);
                local.is_unicast_link_local() == peer.is_unicast_link_local()
                    && u128::from(local) & mask == u128::from(peer) & mask
            }
            _ => false,
        }
    }
}

fn usable(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(ip) => ip.octets()[0] != 0 && !ip.is_broadcast(),
            IpAddr::V6(ip) => ip.to_ipv4_mapped().is_none(),
        }
}

#[derive(Debug)]
struct Cable {
    name: String,
    kind: Transport,
    driver: String,
    up: bool,
    addresses: Vec<Address>,
    #[cfg(target_os = "linux")]
    usb_device: Option<std::path::PathBuf>,
}

impl Cable {
    #[cfg(target_os = "linux")]
    fn usb_port(&self) -> Result<Option<safety::UsbPort>> {
        self.usb_device
            .as_deref()
            .map(safety::UsbPort::inspect)
            .transpose()
    }

    fn view(&self) -> Interface {
        let address = self
            .addresses
            .iter()
            .map(|a| a.ip.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        #[cfg(target_os = "linux")]
        let blocked = self.usb_port().is_err();
        #[cfg(not(target_os = "linux"))]
        let blocked = false;
        let state = if blocked {
            "USB connection blocked"
        } else if !self.up {
            "link down"
        } else if address.is_empty() {
            "link up, no usable address"
        } else {
            "interface ready"
        };
        Interface {
            name: self.name.clone(),
            transport: self.kind,
            address,
            status: format!("{} · {} · {state}", self.kind.label(), self.driver),
            up: self.up,
            ready: !blocked && self.up && !self.addresses.is_empty(),
        }
    }
}

#[derive(Default)]
struct Scan {
    cables: Vec<Cable>,
    devices: Vec<String>,
    #[cfg(target_os = "linux")]
    usb: Vec<usb_helper::Candidate>,
}

// One selection per session. Keep the owner of a temporary USB adapter alive
// from discovery through the last transfer, even when another link appears.
struct Selection {
    name: String,
    transport: Transport,
    addresses: Vec<Address>,
    peer: Option<IpAddr>,
    #[cfg(target_os = "linux")]
    usb_port: Option<safety::UsbPort>,
    #[cfg(target_os = "linux")]
    helper: Option<usb_helper::Helper>,
}

impl Selection {
    fn new(cable: &Cable, addresses: Vec<Address>, peer: Option<IpAddr>) -> Result<Self> {
        Ok(Self {
            name: cable.name.clone(),
            transport: cable.kind,
            addresses,
            peer,
            #[cfg(target_os = "linux")]
            usb_port: cable.usb_port()?,
            #[cfg(target_os = "linux")]
            helper: None,
        })
    }
}

pub fn interfaces() -> Result<Vec<Interface>> {
    Ok(scan()?.cables.iter().map(Cable::view).collect())
}

pub(crate) fn diagnostic_interfaces() -> Result<(Vec<Interface>, Vec<String>)> {
    let scan = scan()?;
    Ok((scan.cables.iter().map(Cable::view).collect(), scan.devices))
}

fn parse_peer(text: &str, name: &str, index: u32) -> Result<IpAddr> {
    let input = text.trim();
    let input = input
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(input);
    let (literal, zone) = input
        .split_once('%')
        .map_or((input, None), |(ip, zone)| (ip, Some(zone)));
    let ip: IpAddr = literal
        .parse()
        .context("Enter the other computer's cable IP address")?;
    if let Some(zone) = zone {
        ensure!(
            matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local()),
            "An interface scope is only valid on a link-local IPv6 address"
        );
        ensure!(
            zone.eq_ignore_ascii_case(name) || zone.parse::<u32>().ok() == Some(index),
            "Use the local interface scope %{name}, or omit the scope from the peer address"
        );
    }
    ensure!(usable(ip), "Enter a unicast address on the cable");
    Ok(ip)
}

fn select(scan: &Scan, options: &Options) -> Result<Selection> {
    let raw_peer = options.peer.as_deref().filter(|s| !s.trim().is_empty());
    let selected = options
        .interface
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    if let Some(name) = selected {
        ensure!(
            scan.cables
                .iter()
                .any(|cable| cable.name.eq_ignore_ascii_case(name)),
            "{name} is not a recognized direct USB or Thunderbolt interface"
        );
    }
    let mut last_error = None;
    let mut candidates: Vec<_> = scan
        .cables
        .iter()
        .filter(|cable| {
            cable.up && selected.is_none_or(|name| cable.name.eq_ignore_ascii_case(name))
        })
        .collect();
    candidates.sort_by_key(|cable| cable.kind != Transport::Thunderbolt);
    for cable in candidates {
        let mut addresses = cable.addresses.clone();
        addresses.sort_by_key(|address| match address.ip {
            IpAddr::V6(ip) if ip.is_unicast_link_local() => 0,
            IpAddr::V4(ip) if ip.is_link_local() => 1,
            IpAddr::V6(_) => 2,
            IpAddr::V4(_) => 3,
        });
        if let Some(text) = raw_peer {
            for address in addresses {
                match parse_peer(text, &cable.name, address.index) {
                    Ok(peer) if address.directly_reaches(peer) => {
                        return Selection::new(cable, vec![address], Some(peer));
                    }
                    Ok(_) => {}
                    Err(error) => last_error = Some(error),
                }
            }
        } else if !addresses.is_empty() {
            let mut ipv4 = false;
            let mut ipv6 = false;
            addresses.retain(|address| {
                let used = if address.ip.is_ipv4() {
                    &mut ipv4
                } else {
                    &mut ipv6
                };
                !std::mem::replace(used, true)
            });
            return Selection::new(cable, addresses, None);
        }
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    if raw_peer.is_some() {
        bail!(
            "The peer address is outside the selected cable's subnet, or the cable has no usable address"
        );
    }
    bail!(crate::SessionError::NoInterface)
}

pub fn probe_peer(options: &Options) -> Result<()> {
    let selected = select(&scan()?, options)?;
    let peer = selected
        .peer
        .context("A peer address is required for the probe")?;
    establish(selected.addresses[0], peer, PROBE, &[]).map(|_| ())
}

pub fn doctor(options: &Options) -> Result<String> {
    let mut lines = vec![
        crate::diagnostics::ConnectionMonitor::default()
            .poll()
            .text(),
    ];
    if options
        .peer
        .as_ref()
        .is_some_and(|peer| !peer.trim().is_empty())
    {
        lines.push(match probe_peer(options) {
            Ok(()) => "Peer reachable over the cable.".into(),
            Err(error) => format!("Peer probe failed: {error:#}. Open pairing on the peer and check its firewall if necessary."),
        });
    }
    Ok(lines.join("\n"))
}

fn socket(address: Address, kind: Type, protocol: Protocol) -> io::Result<Socket> {
    let domain = if address.ip.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, kind, Some(protocol))?;
    if address.ip.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    pin(&SockRef::from(&socket), address, kind == Type::DGRAM)?;
    Ok(socket)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn pin(socket: &SockRef<'_>, address: Address, _datagram: bool) -> io::Result<()> {
    let index = std::num::NonZeroU32::new(address.index).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Missing cable interface index")
    })?;
    if address.ip.is_ipv4() {
        socket.bind_device_by_index_v4(Some(index))
    } else {
        socket.bind_device_by_index_v6(Some(index))
    }
}

#[cfg(target_os = "linux")]
fn pin_accepted(stream: &TcpStream, address: Address) -> io::Result<()> {
    // Linux TCP inherits the listener's binding. Setting an already-bound interface
    // requires CAP_NET_RAW, even when setting the same interface index again.
    let socket = SockRef::from(stream);
    let index = if address.ip.is_ipv4() {
        socket.device_index_v4()?
    } else {
        socket.device_index_v6()?
    };
    if index.is_some_and(|index| index.get() == address.index) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Accepted socket did not inherit the cable interface binding",
        ))
    }
}

#[cfg(not(target_os = "linux"))]
fn pin_accepted(stream: &TcpStream, address: Address) -> io::Result<()> {
    pin(&SockRef::from(stream), address, false)
}

#[cfg(windows)]
fn pin(socket: &SockRef<'_>, address: Address, datagram: bool) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;

    #[link(name = "Ws2_32")]
    unsafe extern "system" {
        fn setsockopt(socket: usize, level: i32, option: i32, value: *const u8, size: i32) -> i32;
        fn WSAGetLastError() -> i32;
    }
    // IP*_UNICAST_IF selects egress. TCP ingress relies on a bound local address
    // and Windows strong-host receive, checked for that address family in scan().
    let level = if address.ip.is_ipv4() { 0 } else { 41 };
    let set = |option, value: u32| {
        let value = value.to_ne_bytes();
        // The raw socket remains borrowed for the call and value is a Winsock DWORD.
        let result = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                level,
                option,
                value.as_ptr(),
                4,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
        }
    };
    let unicast_index = if address.ip.is_ipv4() {
        address.index.to_be()
    } else {
        address.index
    };
    const UNICAST_IF: i32 = 31;
    const IFLIST: i32 = 28;
    const ADD_IFLIST: i32 = 29;
    set(UNICAST_IF, unicast_index)?;
    if datagram {
        set(IFLIST, 1)?;
        set(ADD_IFLIST, address.index)?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn pin(_socket: &SockRef<'_>, _address: Address, _datagram: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Cable socket binding is unavailable on this OS",
    ))
}

struct Discovery {
    listen: UdpSocket,
    send: UdpSocket,
    group: SocketAddr,
}

impl Discovery {
    fn new(address: Address) -> io::Result<Self> {
        let listen = socket(address, Type::DGRAM, Protocol::UDP)?;
        let send = socket(address, Type::DGRAM, Protocol::UDP)?;
        let group = match address.ip {
            IpAddr::V4(local) => {
                listen
                    .bind(&SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), DISCOVERY_PORT).into())?;
                listen.join_multicast_v4(&DISCOVERY_V4, &local)?;
                send.set_multicast_if_v4(&local)?;
                send.set_multicast_ttl_v4(1)?;
                SocketAddr::new(DISCOVERY_V4.into(), DISCOVERY_PORT)
            }
            IpAddr::V6(_) => {
                listen
                    .bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), DISCOVERY_PORT).into())?;
                listen.join_multicast_v6(&DISCOVERY_V6, address.index)?;
                send.set_multicast_if_v6(address.index)?;
                send.set_multicast_hops_v6(1)?;
                SocketAddrV6::new(DISCOVERY_V6, DISCOVERY_PORT, 0, address.index).into()
            }
        };
        send.bind(&address.socket(0).into())?;
        listen.set_nonblocking(true)?;
        Ok(Self {
            listen: listen.into(),
            send: send.into(),
            group,
        })
    }

    fn advertise(&self, mode: Mode, id: NodeId) -> io::Result<()> {
        let mut bytes = [0; 24];
        bytes[..8].copy_from_slice(mode.discovery());
        bytes[8..].copy_from_slice(&id);
        self.send.send_to(&bytes, self.group)?;
        Ok(())
    }
}

struct Endpoint {
    address: Address,
    listener: TcpListener,
    discovery: Option<Discovery>,
    next_attempt: Instant,
}

impl Endpoint {
    fn new(address: Address, port: u16) -> io::Result<Self> {
        let server = socket(address, Type::STREAM, Protocol::TCP)?;
        #[cfg(unix)]
        server.set_reuse_address(true)?;
        server.bind(&address.socket(port).into())?;
        server.listen(4)?;
        server.set_nonblocking(true)?;
        Ok(Self {
            address,
            listener: server.into(),
            discovery: None,
            next_attempt: Instant::now(),
        })
    }

    fn accept(&self, mode: Mode, id: NodeId, manual: Option<IpAddr>) -> Result<Option<TcpStream>> {
        let (mut stream, origin) = match self.listener.accept() {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !self.address.directly_reaches(origin.ip())
            || manual.is_some_and(|peer| peer != origin.ip())
        {
            return Ok(None);
        }
        stream.set_nonblocking(false)?;
        pin_accepted(&stream, self.address)?;
        preface_limits(&stream)?;
        let accepted = accept_preface(
            &mut stream,
            mode,
            id,
            manual.is_none(),
            origin.ip() < self.address.ip,
        )
        .unwrap_or(false);
        Ok(accepted.then_some(stream))
    }
}

fn accept_preface(
    stream: &mut (impl Read + Write),
    mode: Mode,
    id: NodeId,
    automatic: bool,
    peer_has_lower_address: bool,
) -> io::Result<bool> {
    let magic = read_array::<8>(stream)?;
    if &magic == PROBE {
        stream.write_all(ACCEPTED)?;
        return Ok(false);
    }
    if &magic == mode.direct() {
        stream.write_all(ACCEPTED)?;
        // Both computers may have tried dialing. Wait for confirmation so a
        // socket left in the listener queue by a timed-out dial is discarded.
        let confirmation = read_array::<8>(stream)?;
        return Ok(&confirmation == DIRECT_CONFIRMED);
    }
    let valid = if &magic == mode.manual() {
        peer_has_lower_address
    } else if &magic == mode.automatic() && automatic {
        let identities = read_array::<32>(stream)?;
        identities[16..] == id && identities[..16] < id[..]
    } else {
        false
    };
    if valid {
        stream.write_all(ACCEPTED)?;
    }
    Ok(valid)
}

fn preface_limits(stream: &TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(PREFACE_WAIT))?;
    stream.set_write_timeout(Some(PREFACE_WAIT))?;
    stream.set_nodelay(true)
}

fn establish(address: Address, peer: IpAddr, magic: &[u8; 8], data: &[u8]) -> Result<TcpStream> {
    ensure!(
        address.directly_reaches(peer),
        "Peer is not on the selected cable"
    );
    let client = socket(address, Type::STREAM, Protocol::TCP)?;
    client.bind(&address.socket(0).into())?;
    client
        .connect_timeout(
            &address.peer_socket(peer, SESSION_PORT).into(),
            CONNECT_WAIT,
        )
        .context("Could not reach the pairing listener on the selected cable")?;
    let mut stream: TcpStream = client.into();
    preface_limits(&stream)?;
    initiate_preface(&mut stream, magic, data)?;
    Ok(stream)
}

fn initiate_preface(stream: &mut (impl Read + Write), magic: &[u8; 8], data: &[u8]) -> Result<()> {
    stream.write_all(magic)?;
    stream.write_all(data)?;
    let reply = read_array::<8>(stream)?;
    ensure!(
        &reply == ACCEPTED,
        "Peer did not recognize the cable pairing protocol"
    );
    if magic == DIRECT || magic == BENCH_DIRECT {
        stream.write_all(DIRECT_CONFIRMED)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn establish_direct(address: Address, peer: IpAddr, mode: Mode) -> Result<TcpStream> {
    match establish(address, peer, mode.direct(), &[]) {
        Ok(stream) => Ok(stream),
        Err(error)
            if address.ip < peer
                && error.downcast_ref::<io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                    )
                }) =>
        {
            // Older peers close an unrecognized preface without a reply.
            establish(address, peer, mode.manual(), &[])
        }
        Err(error) => Err(error),
    }
}

pub(crate) enum ConnectStatus {
    Link(LinkStatus),
    PortBusy(String),
    Detail(String),
}

fn pairing_endpoints(
    name: &str,
    addresses: &[Address],
    port: u16,
    cancel: &AtomicBool,
    mut status: impl FnMut(ConnectStatus),
) -> Result<Vec<Endpoint>> {
    let mut waiting = false;
    'retry: while !cancel.load(Ordering::Relaxed) {
        let mut endpoints = Vec::new();
        let mut failures = Vec::new();
        for &address in addresses {
            match Endpoint::new(address, port) {
                Ok(endpoint) => endpoints.push(endpoint),
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                    // Release any addresses already opened so a waiting
                    // session cannot hold part of the cable's listener set.
                    drop(endpoints);
                    if !waiting {
                        status(ConnectStatus::PortBusy(format!(
                            "Pairing port {port} is in use on {name}. Pairing will continue when it is free."
                        )));
                        waiting = true;
                    }
                    thread::sleep(PORT_RETRY_DELAY);
                    continue 'retry;
                }
                Err(error) => failures.push((address, error)),
            }
        }
        for (address, error) in failures {
            status(ConnectStatus::Detail(format!(
                "Could not open {} on {name}: {error}",
                address.ip
            )));
        }
        ensure!(
            !endpoints.is_empty(),
            "Could not open a pairing socket on {name}. Check the cable and network adapter."
        );
        return Ok(endpoints);
    }
    bail!("Pairing canceled")
}

pub(crate) fn connect(
    options: &Options,
    cancel: &AtomicBool,
    status: impl FnMut(ConnectStatus),
) -> Result<(TcpStream, bool, LinkGuard)> {
    connect_mode(options, cancel, Mode::Pair, status)
}

fn connect_mode(
    options: &Options,
    cancel: &AtomicBool,
    mode: Mode,
    mut status: impl FnMut(ConnectStatus),
) -> Result<(TcpStream, bool, LinkGuard)> {
    let link = setup::prepare(options, cancel, &mut status)?;
    let (stream, client) = find_peer(&link, cancel, mode, status)?;
    let guard = watch(&stream, link)?;
    Ok((stream, client, guard))
}

fn find_peer(
    link: &Selection,
    cancel: &AtomicBool,
    mode: Mode,
    mut status: impl FnMut(ConnectStatus),
) -> Result<(TcpStream, bool)> {
    let name = &link.name;
    let manual = link.peer;
    let mut endpoints =
        pairing_endpoints(name, &link.addresses, SESSION_PORT, cancel, &mut status)?;
    // The listener may have spent time waiting for another instance to exit.
    #[cfg(target_os = "linux")]
    if let Some(port) = &link.usb_port {
        port.check()?;
    }
    if manual.is_none() {
        for endpoint in &mut endpoints {
            match Discovery::new(endpoint.address) {
                Ok(discovery) => endpoint.discovery = Some(discovery),
                Err(error) => status(ConnectStatus::Detail(format!(
                    "Discovery unavailable for {}: {error}. Manual pairing is available.",
                    endpoint.address.ip
                ))),
            }
        }
    }
    let multicast = endpoints
        .iter()
        .any(|endpoint| endpoint.discovery.is_some());
    ensure!(
        manual.is_some() || multicast || cfg!(target_os = "linux"),
        "Discovery could not start on {name}. Try manual pairing on both computers."
    );
    let mut id = [0; 16];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut id)
        .map_err(|_| anyhow::anyhow!("Could not generate a discovery identifier"))?;
    status(ConnectStatus::Detail(format!(
        "{} on {} ({})",
        if manual.is_some() {
            "Waiting for manual peer"
        } else if !multicast {
            "Waiting for a known cable peer"
        } else {
            "Discovering peers"
        },
        name,
        endpoints
            .iter()
            .map(|endpoint| endpoint.address.socket(SESSION_PORT).to_string())
            .collect::<Vec<_>>()
            .join(", "),
    )));
    let mut next_advertisement = Instant::now();
    let mut next_link_check = Instant::now() + Duration::from_secs(1);
    let mut discovery_error_reported = false;
    #[cfg(target_os = "linux")]
    let direct_delay = DIRECT_RETRY_DELAY
        + Duration::from_millis(u64::from(u16::from_be_bytes([id[0], id[1]]) / 128));
    #[cfg(target_os = "linux")]
    let mut next_direct_attempt = Instant::now() + direct_delay;
    #[cfg(target_os = "linux")]
    let mut try_usb_echo =
        manual.is_none() && name.starts_with("udtusb") && link.transport != Transport::Thunderbolt;
    while !cancel.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= next_link_check {
            next_link_check = now + Duration::from_secs(1);
            #[cfg(target_os = "linux")]
            if let Some(port) = &link.usb_port {
                port.check()?;
            }
            ensure!(
                scan()?.cables.iter().any(|cable| cable.up
                    && cable.name == *name
                    && cable.kind == link.transport
                    && endpoints
                        .iter()
                        .any(|endpoint| cable.addresses.contains(&endpoint.address))),
                "The cable changed during setup. Reconnect the cable to try again."
            );
        }
        for endpoint in &mut endpoints {
            if let Some(stream) = endpoint.accept(mode, id, manual)? {
                return Ok((stream, false));
            }
            if let Some(peer) = manual {
                if endpoint.address.ip < peer && now >= endpoint.next_attempt {
                    endpoint.next_attempt = now + Duration::from_millis(600);
                    if let Ok(stream) = establish(endpoint.address, peer, mode.manual(), &[]) {
                        return Ok((stream, true));
                    }
                }
                continue;
            }
            let Some(discovery) = &endpoint.discovery else {
                continue;
            };
            if now >= next_advertisement
                && let Err(error) = discovery.advertise(mode, id)
                && !discovery_error_reported
            {
                status(ConnectStatus::Detail(format!(
                    "Discovery send on {name} failed: {error}. Check the cable or use manual pairing."
                )));
                discovery_error_reported = true;
            }
            for _ in 0..8 {
                let mut packet = [0; 25];
                match discovery.listen.recv_from(&mut packet) {
                    Ok((24, from))
                        if &packet[..8] == mode.discovery()
                            && endpoint.address.directly_reaches(from.ip()) =>
                    {
                        if packet[8..24] <= id[..] || now < endpoint.next_attempt {
                            continue;
                        }
                        endpoint.next_attempt = now + Duration::from_millis(200);
                        let mut handshake = [0; 32];
                        handshake[..16].copy_from_slice(&id);
                        handshake[16..].copy_from_slice(&packet[8..24]);
                        if let Ok(stream) =
                            establish(endpoint.address, from.ip(), mode.automatic(), &handshake)
                        {
                            return Ok((stream, true));
                        }
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error).context("Peer discovery receive failed"),
                }
            }
        }
        if now >= next_advertisement {
            next_advertisement = now + Duration::from_millis(625);
        }
        #[cfg(target_os = "linux")]
        if now >= next_direct_attempt && !cancel.load(Ordering::Relaxed) {
            next_direct_attempt = now + direct_delay;
            // An outbound connection can work when the firewall drops incoming
            // discovery or pairing traffic. Use a configured peer or a single
            // peer already known on this cable.
            let peers = if let Some(peer) = manual {
                endpoints
                    .iter()
                    .filter(|endpoint| endpoint.address.ip > peer)
                    .map(|endpoint| (endpoint.address, peer))
                    .collect()
            } else {
                let mut peers = linux_direct_peers(name, &endpoints);
                // A helper already started by the standalone file script
                // blocks UDP discovery. Prompt neighbor discovery once on
                // the verified TAP, then dial only a single known peer.
                if peers.is_empty() && try_usb_echo {
                    try_usb_echo = false;
                    let index = endpoints[0].address.index;
                    let _ = Command::new("/usr/bin/ping")
                        .args([
                            "-6",
                            "-n",
                            "-c",
                            "1",
                            "-w",
                            "1",
                            &format!("ff02::1%{index}"),
                        ])
                        .output();
                    peers = linux_direct_peers(name, &endpoints);
                }
                peers
            };
            for (address, peer) in peers {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(stream) = establish_direct(address, peer, mode) {
                    status(ConnectStatus::Detail(format!(
                        "Connected directly to the cable peer on {name}."
                    )));
                    return Ok((stream, true));
                }
            }
        }
        thread::sleep(Duration::from_millis(35));
    }
    bail!("Pairing canceled")
}

pub fn benchmark(
    options: &Options,
    cancel: &AtomicBool,
    bytes: u64,
    mut status: impl FnMut(String),
) -> Result<String> {
    const MIB: u64 = 1024 * 1024;
    ensure!(
        (MIB..=16 * 1024 * MIB).contains(&bytes),
        "Benchmark size must be between 1 MiB and 16 GiB"
    );
    let (stream, initiator, link) = connect_mode(options, cancel, Mode::Benchmark, |update| {
        status(match update {
            ConnectStatus::Link(link) => link.to_string(),
            ConnectStatus::Detail(message) | ConnectStatus::PortBusy(message) => message,
        });
    })?;
    link.finish(benchmark_stream(stream, initiator, bytes, cancel, status))
}

fn benchmark_stream(
    mut stream: TcpStream,
    initiator: bool,
    bytes: u64,
    cancel: &AtomicBool,
    mut status: impl FnMut(String),
) -> Result<String> {
    const MIB: u64 = 1024 * 1024;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(&bytes.to_be_bytes())?;
    let peer_bytes = read_array(&mut stream)?;
    ensure!(
        u64::from_be_bytes(peer_bytes) == bytes,
        "Use the same benchmark size on both computers"
    );
    let mut buffer = vec![0; MIB as usize];
    let mut transfer = |sending| {
        status(
            if sending {
                "Measuring raw TCP upload…"
            } else {
                "Measuring raw TCP download…"
            }
            .into(),
        );
        measure(&mut stream, &mut buffer, bytes, sending, cancel)
    };
    let (sent, received) = if initiator {
        (transfer(true)?, transfer(false)?)
    } else {
        let received = transfer(false)?;
        (transfer(true)?, received)
    };
    let mib = bytes as f64 / MIB as f64;
    Ok(format!(
        "Raw TCP over the cable ({mib:.0} MiB each way): upload {:.2} MiB/s, download {:.2} MiB/s",
        mib / sent.as_secs_f64(),
        mib / received.as_secs_f64()
    ))
}

pub(crate) struct LinkGuard {
    _stop: mpsc::Sender<()>,
    failure: mpsc::Receiver<anyhow::Error>,
    selection: Selection,
}

#[cfg(target_os = "linux")]
fn usb_connected(port: &safety::UsbPort) -> Result<bool> {
    match port.check() {
        Ok(()) => Ok(true),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error)
                == Some(libc::ENODEV) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

impl LinkGuard {
    pub(crate) fn details(&self) -> (Transport, &str) {
        (self.selection.transport, &self.selection.name)
    }

    // Preserve the port fault instead of reporting the resulting socket error.
    pub(crate) fn finish<T>(&self, result: Result<T>) -> Result<T> {
        if let Ok(error) = self.failure.try_recv() {
            return Err(error);
        }
        // Hardware or the helper can close the connection before the next poll.
        #[cfg(target_os = "linux")]
        if result.is_err()
            && let Some(port) = &self.selection.usb_port
        {
            usb_connected(port)?;
        }
        result
    }
}

fn watch(stream: &TcpStream, selection: Selection) -> Result<LinkGuard> {
    let bound = stream.local_addr()?;
    let scoped_index = match bound {
        SocketAddr::V6(ip) => ip.scope_id(),
        SocketAddr::V4(_) => 0,
    };
    let mut candidates = selection.addresses.iter().filter(|address| {
        address.ip == bound.ip() && (scoped_index == 0 || scoped_index == address.index)
    });
    let &address = candidates
        .next()
        .context("The connected socket's cable address disappeared")?;
    ensure!(
        candidates.next().is_none(),
        "More than one cable adapter has the connected socket's address"
    );
    let carrier = link_checker(selection.name.clone(), address)?;
    watch_carrier(stream, selection, carrier)
}

fn watch_carrier(
    stream: &TcpStream,
    selection: Selection,
    carrier: impl Fn() -> bool + Send + 'static,
) -> Result<LinkGuard> {
    #[cfg(target_os = "linux")]
    let port = selection.usb_port.clone();
    let check = move || -> Result<bool> {
        #[cfg(target_os = "linux")]
        if let Some(port) = &port
            && !usb_connected(port)?
        {
            return Ok(false);
        }
        Ok(carrier())
    };
    ensure!(check()?, "Cable disconnected before the session started");
    let stream = stream.try_clone()?;
    let (stop, signal) = mpsc::channel();
    let (failed, failure) = mpsc::channel();
    thread::Builder::new()
        .name("cable-carrier".into())
        .spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                signal.recv_timeout(Duration::from_millis(250))
            {
                match check() {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => {
                        let _ = failed.send(error);
                    }
                }
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        })?;
    Ok(LinkGuard {
        _stop: stop,
        failure,
        selection,
    })
}

fn measure(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    bytes: u64,
    sending: bool,
    cancel: &AtomicBool,
) -> Result<Duration> {
    let start = Instant::now();
    let mut remaining = bytes;
    while remaining != 0 {
        ensure!(!cancel.load(Ordering::Relaxed), "Benchmark canceled");
        let count = remaining.min(buffer.len() as u64) as usize;
        if sending {
            stream.write_all(&buffer[..count])?;
        } else {
            stream.read_exact(&mut buffer[..count])?;
        }
        remaining -= count as u64;
    }
    if sending {
        let acknowledgment = read_array::<8>(stream)?;
        ensure!(
            &acknowledgment == ACCEPTED,
            "Peer did not acknowledge the benchmark bytes"
        );
    } else {
        stream.write_all(ACCEPTED)?;
    }
    Ok(start.elapsed())
}

#[cfg(test)]
mod tests;
