use anyhow::{Context, Result, bail, ensure};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::{
    io::{self, Read, Write},
    net::{
        IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV6, TcpListener, TcpStream,
        UdpSocket,
    },
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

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
    bail!("No ready direct USB or Thunderbolt interface. Connect the cable and run doctor.");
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
    let mut magic = [0; 8];
    stream.read_exact(&mut magic)?;
    if &magic == PROBE {
        stream.write_all(ACCEPTED)?;
        return Ok(false);
    }
    if &magic == mode.direct() {
        stream.write_all(ACCEPTED)?;
        // Both computers may have tried dialing. Wait for confirmation so a
        // socket left in the listener queue by a timed-out dial is discarded.
        let mut confirmation = [0; 8];
        stream.read_exact(&mut confirmation)?;
        return Ok(&confirmation == DIRECT_CONFIRMED);
    }
    let valid = if &magic == mode.manual() {
        peer_has_lower_address
    } else if &magic == mode.automatic() && automatic {
        let mut identities = [0; 32];
        stream.read_exact(&mut identities)?;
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
    let mut reply = [0; 8];
    stream.read_exact(&mut reply)?;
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
    let mut peer_bytes = [0; 8];
    stream.read_exact(&mut peer_bytes)?;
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

#[cfg(target_os = "macos")]
fn link_checker(name: String, address: Address) -> Result<impl Fn() -> bool + Send + 'static> {
    Ok(move || {
        let mut ifconfig = Command::new("/sbin/ifconfig");
        ifconfig.arg("-v").arg(&name).env("LC_ALL", "C");
        let Ok(output) = command(ifconfig, "ifconfig") else {
            return false;
        };
        let index = output
            .lines()
            .next()
            .and_then(|head| head.rsplit_once(" index "))
            .and_then(|(_, index)| index.parse::<u32>().ok());
        index == Some(address.index)
            && output.lines().any(|line| line.trim() == "status: active")
            && output.lines().any(|line| {
                let mut tokens = line.split_whitespace();
                matches!(tokens.next(), Some("inet" | "inet6"))
                    && tokens
                        .next()
                        .and_then(|ip| ip.split('%').next())
                        .and_then(|ip| ip.parse().ok())
                        == Some(address.ip)
            })
    })
}

#[cfg(windows)]
fn link_checker(_name: String, address: Address) -> Result<impl Fn() -> bool + Send + 'static> {
    use windows_sys::Win32::{
        NetworkManagement::{
            IpHelper::{
                GetIfEntry2, GetUnicastIpAddressEntry, MIB_IF_ROW2, MIB_UNICASTIPADDRESS_ROW,
            },
            Ndis::{IfOperStatusUp, MediaConnectStateDisconnected},
        },
        Networking::WinSock::{
            AF_INET, AF_INET6, IpDadStatePreferred, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
        },
    };

    let interface = move || -> Option<MIB_IF_ROW2> {
        let mut row = MIB_IF_ROW2 {
            InterfaceIndex: address.index,
            ..Default::default()
        };
        // GetIfEntry2 writes the initialized MIB row using its index as the key.
        (unsafe { GetIfEntry2(&mut row) } == 0).then_some(row)
    };
    let first = interface().context("Could not read the Windows cable adapter's carrier state")?;
    // Value is the complete NET_LUID representation, which identifies this adapter.
    let adapter_id = unsafe { first.InterfaceLuid.Value };
    let socket_address = match address.ip {
        IpAddr::V4(ip) => {
            let mut address = SOCKADDR_IN {
                sin_family: AF_INET,
                ..Default::default()
            };
            address.sin_addr.S_un.S_addr = u32::from_ne_bytes(ip.octets());
            SOCKADDR_INET { Ipv4: address }
        }
        IpAddr::V6(ip) => {
            let mut sockaddr = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                ..Default::default()
            };
            sockaddr.sin6_addr.u.Byte = ip.octets();
            if ip.is_unicast_link_local() {
                sockaddr.Anonymous.sin6_scope_id = address.index;
            }
            SOCKADDR_INET { Ipv6: sockaddr }
        }
    };
    Ok(move || {
        let Some(row) = interface() else { return false };
        if row.OperStatus != IfOperStatusUp
            || row.MediaConnectState == MediaConnectStateDisconnected
            || unsafe { row.InterfaceLuid.Value } != adapter_id
        {
            return false;
        }
        let mut local = MIB_UNICASTIPADDRESS_ROW {
            Address: socket_address,
            InterfaceLuid: row.InterfaceLuid,
            ..Default::default()
        };
        // The union's address and family are initialized above and the LUID selects the adapter.
        (unsafe { GetUnicastIpAddressEntry(&mut local) == 0 })
            && local.DadState == IpDadStatePreferred
            && local.OnLinkPrefixLength == address.prefix
    })
}

#[cfg(target_os = "linux")]
fn link_checker(name: String, address: Address) -> Result<impl Fn() -> bool + Send + 'static> {
    let carrier = std::path::Path::new("/sys/class/net")
        .join(&name)
        .join("carrier");
    Ok(move || {
        std::fs::read_to_string(&carrier).is_ok_and(|value| value.trim() == "1")
            && linux_links(Some(&name)).is_ok_and(|links| {
                links.iter().any(|link| {
                    link.ifname == name
                        && link.up()
                        && link.addresses().any(|entry| entry == address)
                })
            })
    })
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn link_checker(_name: String, _address: Address) -> Result<impl Fn() -> bool + Send + 'static> {
    Ok(|| false)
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
        let mut acknowledgment = [0; 8];
        stream.read_exact(&mut acknowledgment)?;
        ensure!(
            &acknowledgment == ACCEPTED,
            "Peer did not acknowledge the benchmark bytes"
        );
    } else {
        stream.write_all(ACCEPTED)?;
    }
    Ok(start.elapsed())
}

fn command(mut command: Command, name: &str) -> Result<String> {
    let output = command
        .output()
        .with_context(|| format!("Could not execute {name}"))?;
    ensure!(
        output.status.success(),
        "{name} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout).with_context(|| format!("{name} output was not UTF-8"))
}

#[cfg(target_os = "macos")]
fn scan() -> Result<Scan> {
    let mut ifconfig = Command::new("/sbin/ifconfig");
    ifconfig.args(["-a", "-v"]).env("LC_ALL", "C");
    let ifconfig = command(ifconfig, "ifconfig")?;
    let mut ioreg = Command::new("/usr/sbin/ioreg");
    ioreg.arg("-w0");
    let ioreg = command(ioreg, "ioreg")?;
    Ok(parse_mac(&ifconfig, &ioreg))
}

#[cfg(any(target_os = "macos", test))]
fn parse_mac(ifconfig: &str, ioreg: &str) -> Scan {
    use std::collections::HashSet;

    let mut ncm_interfaces = HashSet::new();
    let mut ncm_level = None;
    for line in ioreg.lines() {
        let Some((indent, child)) = line.split_once("+-o ") else {
            continue;
        };
        let level = indent.len();
        if ncm_level.is_some_and(|parent| level <= parent) {
            ncm_level = None;
        }
        if child.contains("<class AppleUSBDeviceNCM")
            && child
                .split_whitespace()
                .next()
                .is_some_and(|name| name.starts_with("AppleUSBDeviceNCM"))
        {
            ncm_level = Some(level);
        } else if ncm_level.is_some()
            && child.contains("EthernetInterface,")
            && let Some(name) = child.split_whitespace().next()
        {
            ncm_interfaces.insert(name);
        }
    }

    let blocks: Vec<_> = ifconfig.lines().filter(|line| !line.is_empty()).fold(
        Vec::<Vec<&str>>::new(),
        |mut groups, line| {
            if !line.starts_with(char::is_whitespace) {
                groups.push(vec![line]);
            } else if let Some(last) = groups.last_mut() {
                last.push(line.trim());
            }
            groups
        },
    );
    let name = |line: &str| line.split(':').next().unwrap_or_default().to_owned();
    let thunderbolt: HashSet<_> = blocks
        .iter()
        .filter(|block| block.contains(&"type: IP over Thunderbolt"))
        .map(|block| name(block[0]))
        .collect();
    let mut scan = Scan::default();
    for block in blocks {
        let head = block[0];
        let name = name(head);
        let members: Vec<_> = block
            .iter()
            .filter_map(|line| line.strip_prefix("member: "))
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        let thunderbolt_bridge =
            !members.is_empty() && members.iter().all(|member| thunderbolt.contains(*member));
        let (kind, driver) = if thunderbolt_bridge || thunderbolt.contains(&name) {
            (Transport::Thunderbolt, "macOS Thunderbolt IP")
        } else if ncm_interfaces.contains(name.as_str()) {
            (Transport::Usb, "macOS Apple USB Device NCM")
        } else {
            continue;
        };
        let Some(index) = head
            .rsplit_once(" index ")
            .and_then(|(_, index)| index.parse::<u32>().ok())
        else {
            continue;
        };
        let mut addresses = Vec::new();
        for line in &block[1..] {
            let mut tokens = line.split_whitespace();
            let Some(family) = tokens.next() else {
                continue;
            };
            if family != "inet" && family != "inet6" {
                continue;
            }
            let Some(address) = tokens.next() else {
                continue;
            };
            let Ok(ip) = address.split('%').next().unwrap_or_default().parse() else {
                continue;
            };
            let prefix = match (family, tokens.next(), tokens.next()) {
                ("inet", Some("netmask"), Some(mask)) => {
                    u32::from_str_radix(mask.trim_start_matches("0x"), 16)
                        .ok()
                        .filter(|mask| mask.count_ones() == mask.leading_ones())
                        .map(|mask| mask.leading_ones() as u8)
                }
                ("inet6", Some("prefixlen"), Some(prefix)) => prefix.parse().ok(),
                _ => None,
            };
            if usable(ip)
                && let Some(prefix) = prefix
            {
                addresses.push(Address { ip, prefix, index });
            }
        }
        let up = block.contains(&"status: active")
            && head
                .split_once('<')
                .and_then(|(_, flags)| flags.split_once('>'))
                .is_some_and(|(flags, _)| flags.split(',').any(|flag| flag == "UP"));
        scan.cables.push(Cable {
            name,
            kind,
            driver: driver.to_owned(),
            up,
            addresses,
            #[cfg(target_os = "linux")]
            usb_device: None,
        });
    }
    // The public Apple NCM pair is exposed as en*, ahead of the anpi* private pair.
    scan.cables
        .sort_by_key(|cable| cable.kind == Transport::Usb && cable.name.starts_with("anpi"));
    scan
}

#[cfg(windows)]
fn scan() -> Result<Scan> {
    use std::os::windows::process::CommandExt;

    let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$apple = '^USB\\VID_05AC&PID_190[235](?:[&\\]|$)'
$adapters = @(
  foreach ($a in (Get-NetAdapter -IncludeHidden)) {
    $id = [string]$a.PnPDeviceID
    $tb = $id -like 'USB4\USB4NET*' -or $a.InterfaceDescription -match 'USB4.*P2P|Thunderbolt.*Networking'
    if (!$tb -and $id -notmatch $apple) { continue }
    $addresses = @(
      foreach ($entry in (Get-NetIPInterface -InterfaceIndex $a.ifIndex -ErrorAction SilentlyContinue)) {
        foreach ($v in (Get-NetIPAddress -InterfaceIndex $a.ifIndex -AddressFamily $entry.AddressFamily -ErrorAction SilentlyContinue)) {
          if ($v.AddressState -eq 'Preferred') {
            @{ ip = [string]$v.IPAddress; prefix = [int]$v.PrefixLength; weak_host_receive = [string]$entry.WeakHostReceive }
          }
        }
      }
    )
    @{
      name = [string]$a.Name; thunderbolt = [bool]$tb; up = ($a.Status -eq 'Up');
      index = [int]$a.ifIndex; driver = ([string]$a.DriverFileName + ' ' + [string]$a.DriverVersion).Trim();
      addresses = $addresses
    }
  }
)
$devices = @(
  foreach ($d in (Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue)) {
    if ($d.InstanceId -match $apple) {
      'Apple USB device {0} ({1}), PnP status: {2}' -f $d.InstanceId.Substring(4, 17), $d.FriendlyName, $d.Status
    }
  }
)
@{ adapters = $adapters; devices = $devices } | ConvertTo-Json -Depth 5 -Compress
"#;
    let root = std::env::var_os("SystemRoot").context("Windows SystemRoot is missing")?;
    let mut powershell = Command::new(
        std::path::Path::new(&root).join("System32/WindowsPowerShell/v1.0/powershell.exe"),
    );
    powershell
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .creation_flags(0x08000000);
    parse_windows(&command(powershell, "Windows network diagnostics")?)
}

#[cfg(any(windows, test))]
fn parse_windows(output: &str) -> Result<Scan> {
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Snapshot {
        adapters: Vec<Adapter>,
        devices: Vec<String>,
    }

    #[derive(Deserialize)]
    struct Adapter {
        name: String,
        thunderbolt: bool,
        driver: String,
        up: bool,
        index: u32,
        addresses: Vec<WindowsAddress>,
    }

    #[derive(Deserialize)]
    struct WindowsAddress {
        ip: String,
        prefix: u8,
        weak_host_receive: String,
    }

    let snapshot: Snapshot = serde_json::from_str(output)
        .context("Could not decode Windows network adapter information")?;
    let cables = snapshot
        .adapters
        .into_iter()
        .map(|adapter| Cable {
            name: adapter.name,
            #[cfg(target_os = "linux")]
            usb_device: None,
            kind: if adapter.thunderbolt {
                Transport::Thunderbolt
            } else {
                Transport::Usb
            },
            driver: if adapter.driver.is_empty() {
                "Windows network driver".into()
            } else {
                adapter.driver
            },
            up: adapter.up,
            addresses: adapter
                .addresses
                .into_iter()
                .filter_map(|address| {
                    if !matches!(
                        address.weak_host_receive.as_str(),
                        "Disabled" | "0" | "False"
                    ) {
                        return None;
                    }
                    let (literal, scope) = address.ip.split_once('%').unwrap_or((&address.ip, ""));
                    let ip = literal.parse().ok()?;
                    let index = scope.parse().unwrap_or(adapter.index);
                    (index != 0 && usable(ip)).then_some(Address {
                        ip,
                        prefix: address.prefix,
                        index,
                    })
                })
                .collect(),
        })
        .collect();
    let mut devices = snapshot.devices;
    devices.push("Windows cable sockets require strong-host receive on the chosen adapter.".into());
    Ok(Scan {
        cables,
        devices,
        #[cfg(target_os = "linux")]
        usb: vec![],
    })
}

#[cfg(target_os = "linux")]
fn scan() -> Result<Scan> {
    use std::path::Path;

    Ok(scan_linux(
        linux_links(None)?,
        Path::new("/sys/class/net"),
        Path::new("/sys/bus/usb/devices"),
    ))
}

#[cfg(target_os = "linux")]
fn linux_ip() -> Command {
    use std::path::Path;

    let executable = ["/usr/sbin/ip", "/usr/bin/ip", "/sbin/ip", "/bin/ip"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .unwrap_or("ip");
    Command::new(executable)
}

#[cfg(target_os = "linux")]
fn linux_links(name: Option<&str>) -> Result<Vec<LinuxLink>> {
    let mut ip = linux_ip();
    ip.args(["-j", "address", "show"]);
    if let Some(name) = name {
        ip.args(["dev", name]);
    }
    let output =
        command(ip, "ip address").context("Linux interface discovery requires iproute2")?;
    serde_json::from_str(&output).context("Could not read Linux address information")
}

#[cfg(target_os = "linux")]
fn linux_direct_peers(name: &str, endpoints: &[Endpoint]) -> Vec<(Address, IpAddr)> {
    let mut ip = linux_ip();
    ip.args(["-j", "neigh", "show", "dev", name]);
    let Ok(output) = command(ip, "ip neigh") else {
        return Vec::new();
    };
    direct_peers(&output, endpoints.iter().map(|endpoint| endpoint.address))
}

#[cfg(target_os = "linux")]
fn direct_peers(output: &str, addresses: impl Iterator<Item = Address>) -> Vec<(Address, IpAddr)> {
    #[derive(serde::Deserialize)]
    struct Neighbor {
        dst: IpAddr,
        lladdr: Option<String>,
        #[serde(default)]
        state: Vec<String>,
    }
    let Ok(neighbors) = serde_json::from_str::<Vec<Neighbor>>(output) else {
        return Vec::new();
    };
    let mut peer_mac = None;
    let mut peers = Vec::new();
    for address in addresses {
        let mut peer = None;
        for neighbor in &neighbors {
            let Some(mac) = neighbor.lladdr.as_deref() else {
                continue;
            };
            if !address.directly_reaches(neighbor.dst)
                || !neighbor.state.iter().any(|state| {
                    matches!(
                        state.as_str(),
                        "REACHABLE" | "STALE" | "DELAY" | "PROBE" | "PERMANENT"
                    )
                })
            {
                continue;
            }
            if *peer_mac.get_or_insert(mac) != mac {
                return Vec::new();
            }
            // Prefer an address that can also accept the original preface.
            if peer.is_none_or(|current| current < address.ip && address.ip < neighbor.dst) {
                peer = Some(neighbor.dst);
            }
        }
        if let Some(peer) = peer {
            peers.push((address, peer));
        }
    }
    peers.sort_by_key(|(address, peer)| address.ip >= *peer);
    peers
}

#[cfg(any(target_os = "linux", all(test, unix)))]
#[derive(serde::Deserialize)]
struct LinuxLink {
    ifname: String,
    ifindex: u32,
    #[serde(default)]
    flags: Vec<String>,
    #[serde(default)]
    operstate: String,
    #[serde(default)]
    addr_info: Vec<LinuxAddress>,
}

#[cfg(any(target_os = "linux", all(test, unix)))]
#[derive(serde::Deserialize)]
struct LinuxAddress {
    #[serde(default)]
    local: String,
    #[serde(default)]
    prefixlen: u8,
    #[serde(default)]
    tentative: bool,
    #[serde(default)]
    dadfailed: bool,
    #[serde(default)]
    deprecated: bool,
}

#[cfg(any(target_os = "linux", all(test, unix)))]
impl LinuxLink {
    fn up(&self) -> bool {
        let has = |flag| self.flags.iter().any(|value| value == flag);
        has("UP") && has("LOWER_UP") && matches!(self.operstate.as_str(), "UP" | "UNKNOWN")
    }

    fn addresses(&self) -> impl Iterator<Item = Address> + '_ {
        self.addr_info.iter().filter_map(|address| {
            if address.tentative || address.dadfailed || address.deprecated {
                return None;
            }
            let ip: IpAddr = address.local.parse().ok()?;
            let prefix = address.prefixlen;
            let direct_prefix = if ip.is_ipv4() { 1..=31 } else { 1..=127 };
            (usable(ip) && direct_prefix.contains(&prefix)).then_some(Address {
                ip,
                prefix,
                index: self.ifindex,
            })
        })
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn scan_linux(
    links: Vec<LinuxLink>,
    net_root: &std::path::Path,
    usb_root: &std::path::Path,
) -> Scan {
    use std::fs;

    let mut ranked = Vec::new();
    for link in links {
        let name = link.ifname.as_str();
        if link.ifindex == 0 || name.contains('/') || matches!(name, "" | "." | "..") {
            continue;
        }
        let adapter = net_root.join(name);
        if let Some((product, private, device)) = userspace_ncm(&adapter, usb_root) {
            ranked.push((
                private,
                Cable {
                    name: name.into(),
                    kind: usb_transport(&device),
                    #[cfg(target_os = "linux")]
                    usb_device: Some(device),
                    driver: format!("usb-ncm 05ac:{product}"),
                    up: link.up(),
                    addresses: link.addresses()
                        .filter(|address| matches!(address.ip, IpAddr::V6(ip) if ip.is_unicast_link_local()))
                        .collect(),
                },
            ));
            continue;
        }
        let device = adapter.join("device");
        let Ok(usb_driver) = fs::read_link(device.join("driver")) else {
            continue;
        };
        let (kind, driver, private, _usb_device) =
            match usb_driver.file_name().and_then(|name| name.to_str()) {
                Some("thunderbolt-net") => (
                    Transport::Thunderbolt,
                    "thunderbolt-net".to_owned(),
                    false,
                    None,
                ),
                Some("cdc_ncm") => {
                    let Ok(interface) = fs::canonicalize(&device) else {
                        continue;
                    };
                    let Some(device) = interface.parent() else {
                        continue;
                    };
                    let Some(product) = apple_ncm_product(device) else {
                        continue;
                    };
                    let number =
                        fs::read_to_string(interface.join("bInterfaceNumber")).unwrap_or_default();
                    let private = number.trim() != "00";
                    (
                        usb_transport(device),
                        format!("cdc_ncm 05ac:{product}"),
                        private,
                        Some(device.to_owned()),
                    )
                }
                _ => continue,
            };
        ranked.push((
            private,
            Cable {
                name: name.into(),
                kind,
                driver,
                #[cfg(target_os = "linux")]
                usb_device: _usb_device,
                up: link.up(),
                addresses: link.addresses().collect(),
            },
        ));
    }
    ranked.sort_by_key(|(private, _)| *private);
    let cables: Vec<_> = ranked.into_iter().map(|(_, cable)| cable).collect();

    let mut devices = Vec::new();
    #[cfg(target_os = "linux")]
    let mut usb = Vec::new();
    if let Ok(entries) = fs::read_dir(usb_root) {
        for entry in entries.flatten() {
            if let Some(product) = apple_ncm_product(&entry.path()) {
                devices.push(format!("Apple USB device 05ac:{product} detected"));
                #[cfg(target_os = "linux")]
                if let Some(candidate) = usb_helper::Candidate::inspect(&entry.path()) {
                    usb.push(candidate);
                }
            }
        }
    }
    devices.sort_unstable();
    devices.dedup();
    if !devices.is_empty()
        && !cables
            .iter()
            .any(|cable| cable.kind != Transport::Thunderbolt)
    {
        devices
            .push("The Mac is visible over USB. Waiting for a cdc_ncm or usb-ncm adapter.".into());
    }
    Scan {
        cables,
        devices,
        #[cfg(target_os = "linux")]
        usb,
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn usb_transport(device: &std::path::Path) -> Transport {
    Transport::usb(&std::fs::read_to_string(device.join("speed")).unwrap_or_default())
}

// Accept only a non-persistent TAP tied to a currently claimed Apple NCM
// pair. A virtual adapter name alone is never evidence of a direct cable.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn userspace_ncm(
    adapter: &std::path::Path,
    usb_root: &std::path::Path,
) -> Option<(String, bool, std::path::PathBuf)> {
    use std::fs;
    let name = adapter.file_name()?.to_str()?.strip_prefix("udtusb")?;
    if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let flags = fs::read_to_string(adapter.join("tun_flags")).ok()?;
    let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).ok()?;
    // IFF_TAP and IFF_NO_PI, without IFF_TUN or IFF_PERSIST.
    if flags & 0x1803 != 0x1002 {
        return None;
    }
    let tag = fs::read_to_string(adapter.join("ifalias")).ok()?;
    let mut fields = tag.trim().strip_prefix("usb-direct-transfer:")?.split(':');
    let port = fields.next()?;
    let number = fields.next()?.parse::<u8>().ok()?;
    let pair = fields.next()?.parse::<u8>().ok()?;
    if fields.next().is_some()
        || !matches!(pair, 0 | 2)
        || !port.contains('-')
        || !port
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.'))
    {
        return None;
    }
    let device = usb_root.join(port);
    let product = apple_ncm_product(&device)?;
    if fs::read_to_string(device.join("devnum"))
        .ok()?
        .trim()
        .parse::<u8>()
        .ok()?
        != number
    {
        return None;
    }
    for (i, class, setting) in [(pair, "02", "0"), (pair + 1, "0a", "1")] {
        let interface = device.join(format!("{port}:1.{i}"));
        let driver = fs::read_link(interface.join("driver")).ok()?;
        if driver.file_name()? != "usbfs"
            || fs::read_to_string(interface.join("bInterfaceClass"))
                .ok()?
                .trim()
                != class
            || fs::read_to_string(interface.join("bAlternateSetting"))
                .ok()?
                .trim()
                != setting
        {
            return None;
        }
    }
    Some((product, pair == 2, device))
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn apple_ncm_product(device: &std::path::Path) -> Option<String> {
    let vendor = std::fs::read_to_string(device.join("idVendor")).ok()?;
    let product = std::fs::read_to_string(device.join("idProduct")).ok()?;
    let product = product.trim();
    (vendor.trim().eq_ignore_ascii_case("05ac") && MAC_USB_PRODUCT_IDS.contains(&product))
        .then(|| product.to_owned())
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn scan() -> Result<Scan> {
    bail!("Direct cable adapter detection is unavailable on this OS")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_ipv6_and_rejects_other_subnets() {
        let address = Address {
            ip: "fe80::1".parse().unwrap(),
            prefix: 64,
            index: 6,
        };
        let peer = parse_peer("fe80::2%en6", "en6", 6).unwrap();
        assert!(address.directly_reaches(peer));
        assert_eq!(
            address.peer_socket(peer, SESSION_PORT).to_string(),
            "[fe80::2%6]:48393"
        );
        assert!(parse_peer("fe80::2%en0", "en6", 6).is_err());
        assert!(!address.directly_reaches("2001:db8::1".parse().unwrap()));
        let address = Address {
            ip: "169.254.17.2".parse().unwrap(),
            prefix: 16,
            index: 6,
        };
        assert!(address.directly_reaches("169.254.8.1".parse().unwrap()));
        assert!(!address.directly_reaches("192.168.0.1".parse().unwrap()));
        assert!(!address.directly_reaches("169.254.255.255".parse().unwrap()));
    }

    #[test]
    fn recognizes_macos_drivers_and_excludes_wifi_and_external_adapters() {
        let ifconfig = "en0: flags=8863<UP,RUNNING> mtu 1500 index 4\n\tstatus: active\n\ttype: Wi-Fi\n\
                        en1: flags=8863<UP,RUNNING> mtu 1500 index 5\n\ttype: IP over Thunderbolt\n\
                        bridge0: flags=8863<UP,RUNNING> mtu 1500 index 6\n\tmember: en1 flags=3\n\tstatus: active\n\tinet6 fe80::1%bridge0 prefixlen 64\n\
                        en3: flags=8863<UP,RUNNING> mtu 1500 index 7\n\ttype: USB Ethernet\n\tstatus: active\n\tinet 169.254.17.2 netmask 0xffff0000\n\
                        en9: flags=8863<UP,RUNNING> mtu 1500 index 8\n\ttype: USB Ethernet\n\tstatus: active\n";
        let ioreg = "  +-o AppleUSBDeviceNCM11Data  <class AppleUSBDeviceNCM11Data, id 0x123>\n    +-o en3  <class IOEthernetInterface, id 0x124>\n  +-o en9  <class IOEthernetInterface, id 0x125>\n";
        let scan = parse_mac(ifconfig, ioreg);
        let names: Vec<_> = scan
            .cables
            .iter()
            .map(|cable| cable.name.as_str())
            .collect();
        assert_eq!(names, ["en1", "bridge0", "en3"]);
        let chosen = select(&scan, &Options::default()).unwrap().name;
        assert_eq!(chosen, "bridge0");
        let options = Options {
            interface: None,
            peer: Some("169.254.8.1".into()),
        };
        assert_eq!(select(&scan, &options).unwrap().name, "en3");
    }

    #[test]
    fn macos_prefers_the_public_ncm_pair() {
        let ifconfig = "anpi2: flags=1<UP> index 10\n\tstatus: active\n\tinet6 fe80::1%anpi2 prefixlen 64\n\
                        en7: flags=1<UP> index 11\n\tstatus: active\n\tinet6 fe80::2%en7 prefixlen 64\n";
        let ioreg = "  +-o AppleUSBDeviceNCM11Data <class AppleUSBDeviceNCM11Data>\n\
                        \x20   +-o anpi2 <class IOEthernetInterface, id 0x123>\n\
                        \x20   +-o en7 <class IOEthernetInterface, id 0x124>\n";
        let scan = parse_mac(ifconfig, ioreg);
        assert_eq!(select(&scan, &Options::default()).unwrap().name, "en7");
        let private = Options {
            interface: Some("anpi2".into()),
            peer: None,
        };
        assert_eq!(select(&scan, &private).unwrap().name, "anpi2");
    }

    #[cfg(unix)]
    #[test]
    fn linux_identifies_thunderbolt_by_driver_and_mac_usb_by_product() {
        use std::{fs, os::unix::fs::symlink};

        let fixture = tempfile::tempdir().unwrap();
        let net = fixture.path().join("net");
        let usb = fixture.path().join("usb");
        let mac = usb.join("3-4");
        for (field, value) in [
            ("idVendor", "05ac"),
            ("idProduct", "1902"),
            ("devnum", "11"),
            ("authorized", "1"),
            ("bConfigurationValue", "1"),
        ] {
            fs::create_dir_all(&mac).unwrap();
            fs::write(mac.join(field), value).unwrap();
        }
        for i in [0, 1] {
            fs::create_dir_all(mac.join(format!("3-4:1.{i}"))).unwrap();
        }
        // A name that sounds like Thunderbolt is insufficient.
        for (name, driver) in [("thunderbolt0", "iwlwifi"), ("cable", "thunderbolt-net")] {
            let dir = net.join(name).join("device");
            fs::create_dir_all(&dir).unwrap();
            symlink(
                format!("/sys/bus/thunderbolt/drivers/{driver}"),
                dir.join("driver"),
            )
            .unwrap();
        }
        let snapshot = || {
            scan_linux(
                serde_json::from_str(
                    r#"[
                {"ifname":"thunderbolt0","ifindex":3,"flags":["UP","LOWER_UP"],"operstate":"UP",
                 "addr_info":[{"local":"fe80::3","prefixlen":64}]},
                {"ifname":"cable","ifindex":4,"flags":["UP","LOWER_UP"],"operstate":"UP",
                 "addr_info":[{"local":"fe80::4","prefixlen":64}]}
            ]"#,
                )
                .unwrap(),
                &net,
                &usb,
            )
        };
        let scan = snapshot();
        assert_eq!(scan.cables.len(), 1);
        assert_eq!(scan.cables[0].kind, Transport::Thunderbolt);
        assert_eq!(scan.cables[0].name, "cable");
        #[cfg(target_os = "linux")]
        {
            assert_eq!(scan.usb[0].key, "3-4:11");
            assert!(scan.usb[0].available);
            symlink("/sys/bus/usb/drivers/usbfs", mac.join("3-4:1.0/driver")).unwrap();
            assert!(!snapshot().usb[0].available);
            fs::write(mac.join("idProduct"), "12a8").unwrap();
            assert!(snapshot().usb.is_empty());
        }
    }

    #[cfg(unix)]
    const USB_SPEEDS: [(&str, Transport); 8] = [
        ("480\n", Transport::Usb2),
        (" 5000\n", Transport::Usb3(Usb3Speed::Gbps5)),
        ("10000", Transport::Usb3(Usb3Speed::Gbps10)),
        ("20000", Transport::Usb3(Usb3Speed::Gbps20)),
        ("", Transport::Usb),
        ("12", Transport::Usb),
        ("40000", Transport::Usb),
        ("5000 Mbps", Transport::Usb),
    ];

    #[cfg(unix)]
    #[test]
    fn userspace_tap_requires_a_live_usb_pair_and_link_local_ipv6() {
        use std::{fs, os::unix::fs::symlink};

        let fixture = tempfile::tempdir().unwrap();
        let net = fixture.path().join("net");
        let usb = fixture.path().join("usb");
        let adapter = net.join("udtusb0");
        let mac = usb.join("3-4");
        fs::create_dir_all(&adapter).unwrap();
        fs::create_dir_all(&mac).unwrap();
        fs::write(mac.join("idVendor"), "05ac").unwrap();
        fs::write(mac.join("idProduct"), "1902").unwrap();
        fs::write(mac.join("devnum"), "11").unwrap();
        fs::write(mac.join("authorized"), "1").unwrap();
        fs::write(mac.join("speed"), "480\n").unwrap();
        fs::write(adapter.join("tun_flags"), "0x1002\n").unwrap();
        let tag = adapter.join("ifalias");
        fs::write(&tag, "usb-direct-transfer:3-4:11:0\n").unwrap();
        let scan = || {
            let links = serde_json::from_str(
                r#"[{
                "ifindex":6,"ifname":"udtusb0","operstate":"UNKNOWN","flags":["UP","LOWER_UP"],
                "addr_info":[{"local":"fe80::6","prefixlen":64},
                             {"local":"192.168.0.1","prefixlen":24},
                             {"local":"2001:db8::6","prefixlen":64}]}]"#,
            )
            .unwrap();
            scan_linux(links, &net, &usb)
        };
        for pair in [0, 1] {
            assert!(scan().cables.is_empty());
            let dir = mac.join(format!("3-4:1.{pair}"));
            fs::create_dir(&dir).unwrap();
            fs::write(
                dir.join("bInterfaceClass"),
                if pair == 0 { "02" } else { "0a" },
            )
            .unwrap();
            fs::write(dir.join("bAlternateSetting"), format!(" {pair}\n")).unwrap();
            symlink("/sys/bus/usb/drivers/usbfs", dir.join("driver")).unwrap();
        }
        let snapshot = scan();
        assert_eq!(snapshot.cables[0].kind, Transport::Usb2);
        let Selection {
            name, addresses, ..
        } = select(&snapshot, &Options::default()).unwrap();
        assert_eq!(name, "udtusb0");
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].ip.to_string(), "fe80::6");
        assert_eq!(snapshot.cables[0].driver, "usb-ncm 05ac:1902");
        #[cfg(target_os = "linux")]
        {
            let port = mac.join("port");
            fs::create_dir(&port).unwrap();
            let counter = port.join("over_current_count");
            fs::write(&counter, "1").unwrap();
            let manual = Options {
                interface: Some("udtusb0".into()),
                peer: Some("fe80::7".into()),
            };
            assert!(!snapshot.cables[0].view().ready);
            assert!(select(&snapshot, &manual).is_err());
            assert!(select(&snapshot, &Options::default()).is_err());
            fs::write(&counter, "0").unwrap();
            assert!(select(&snapshot, &manual).is_ok());
        }
        for (rate, kind) in USB_SPEEDS {
            fs::write(mac.join("speed"), rate).unwrap();
            assert_eq!(scan().cables[0].kind, kind);
        }
        fs::write(mac.join("speed"), "480").unwrap();
        for invalid in [
            "usb-direct-transfer:3-4:12:0",
            "usb-direct-transfer:../3-4:11:0",
            "usb-direct-transfer:3-4:11:2",
            "unrelated",
        ] {
            fs::write(&tag, invalid).unwrap();
            assert!(scan().cables.is_empty());
        }
        fs::write(&tag, "usb-direct-transfer:3-4:11:0").unwrap();
        fs::write(adapter.join("tun_flags"), "0x1802").unwrap();
        assert!(scan().cables.is_empty());
        fs::write(adapter.join("tun_flags"), "0x1002").unwrap();
        fs::write(mac.join("3-4:1.1/bAlternateSetting"), "0").unwrap();
        assert!(scan().cables.is_empty());
        fs::write(mac.join("3-4:1.1/bAlternateSetting"), "1").unwrap();
        fs::write(mac.join("idProduct"), "12a8").unwrap();
        assert!(scan().cables.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn linux_filters_adapters_and_uses_the_public_ncm_pair() {
        use std::{fs, os::unix::fs::symlink};

        let fixture = tempfile::tempdir().unwrap();
        let net = fixture.path().join("net");
        let usb = fixture.path().join("usb");
        let apple = usb.join("1-1");
        let generic = usb.join("1-2");
        for (device, vendor, product) in [(&apple, "05ac", "1902"), (&generic, "1234", "1902")] {
            fs::create_dir_all(device).unwrap();
            fs::write(device.join("idVendor"), vendor).unwrap();
            fs::write(device.join("idProduct"), product).unwrap();
            fs::write(device.join("devnum"), "11").unwrap();
            fs::write(device.join("authorized"), "1").unwrap();
        }
        for (name, device, child, number) in [
            ("enx-private", &apple, "1-1:1.2", "02"),
            ("enx-public", &apple, "1-1:1.0", "00"),
            ("enx-external", &generic, "1-2:1.0", "00"),
        ] {
            let interface = device.join(child);
            fs::create_dir(&interface).unwrap();
            fs::write(interface.join("bInterfaceNumber"), number).unwrap();
            symlink("/sys/bus/usb/drivers/cdc_ncm", interface.join("driver")).unwrap();
            fs::create_dir_all(net.join(name)).unwrap();
            symlink(&interface, net.join(name).join("device")).unwrap();
        }

        let links = r#"[
          {"ifindex":10,"ifname":"enx-private","operstate":"UP","flags":["UP","LOWER_UP"],
           "addr_info":[{"local":"fe80::4","prefixlen":64}]},
          {"ifindex":11,"ifname":"enx-public","operstate":"UNKNOWN","flags":["UP","LOWER_UP"],
           "addr_info":[{"local":"fe80::5","prefixlen":64,"tentative":true},
                        {"local":"fe80::6","prefixlen":64,"dadfailed":true},
                        {"local":"fe80::7","prefixlen":64,"deprecated":true},
                        {"local":"fe80::8","prefixlen":64}]},
          {"ifindex":12,"ifname":"enx-external","operstate":"UP","flags":["UP","LOWER_UP"],
           "addr_info":[{"local":"fe80::9","prefixlen":64}]}
        ]"#;
        let snapshot = || scan_linux(serde_json::from_str(links).unwrap(), &net, &usb);
        let scan = snapshot();
        assert_eq!(scan.cables.len(), 2);
        assert_eq!(scan.cables[0].kind, Transport::Usb);
        for (rate, kind) in USB_SPEEDS {
            fs::write(apple.join("speed"), rate).unwrap();
            let updated = snapshot();
            assert_eq!(updated.cables.len(), 2);
            assert!(updated.cables.iter().all(|cable| cable.kind == kind));
        }
        assert_eq!(scan.devices, ["Apple USB device 05ac:1902 detected"]);
        let Selection {
            name, addresses, ..
        } = select(&scan, &Options::default()).unwrap();
        assert_eq!(name, "enx-public");
        assert_eq!(addresses.len(), 1);
        assert_eq!(
            addresses[0].socket(SESSION_PORT).to_string(),
            "[fe80::8%11]:48393"
        );
        #[cfg(target_os = "linux")]
        {
            fs::write(apple.join("authorized"), "0").unwrap();
            assert!(select(&scan, &Options::default()).is_err());
            assert!(scan.cables.iter().all(|c| !c.view().ready));
        }

        let no_adapters = scan_linux(Vec::new(), &net, &usb);
        assert!(
            no_adapters
                .devices
                .iter()
                .any(|entry| entry.contains("Waiting for a cdc_ncm or usb-ncm adapter"))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn port_fault_closes_a_live_session_even_if_the_carrier_stays_up() -> Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let root = tempfile::tempdir()?;
        let device = root.path().join("3-4");
        let port = root.path().join("usb3-port4");
        fs::create_dir(&device)?;
        fs::create_dir(&port)?;
        symlink(&port, device.join("port"))?;
        fs::write(device.join("devnum"), "9")?;
        fs::write(device.join("authorized"), "1")?;
        let counter = port.join("over_current_count");
        fs::write(&counter, "0")?;
        let cable = Cable {
            name: "enx-mac".into(),
            kind: Transport::Usb2,
            driver: "cdc_ncm".into(),
            up: true,
            addresses: vec![],
            usb_device: Some(device.clone()),
        };
        let selection = Selection::new(&cable, vec![], None)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut stream = TcpStream::connect(listener.local_addr()?)?;
        let (_peer, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let guard = watch_carrier(&stream, selection, || true)?;
        fs::write(&counter, "1")?;
        // The USB device itself may disappear as the controller trips.
        fs::rename(&device, root.path().join("gone"))?;
        assert_eq!(stream.read(&mut [0])?, 0);
        let error = guard
            .finish(Err::<(), _>(anyhow::anyhow!("socket closed")))
            .unwrap_err();
        assert!(error.to_string().contains("overcurrent"), "{error:#}");
        Ok(())
    }

    #[test]
    fn direct_preface_accepts_a_higher_address_for_pairing_and_benchmarks() -> Result<()> {
        for mode in [Mode::Pair, Mode::Benchmark] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let mut client = TcpStream::connect(listener.local_addr()?)?;
            preface_limits(&client)?;
            let (mut server, _) = listener.accept()?;
            preface_limits(&server)?;
            let accepted = thread::spawn(move || -> Result<bool> {
                Ok(accept_preface(&mut server, mode, [0; 16], false, false)?)
            });
            initiate_preface(&mut client, mode.direct(), &[])?;
            assert!(accepted.join().unwrap()?);
        }
        Ok(())
    }

    #[test]
    fn direct_preface_requires_confirmation_and_an_active_mode() -> Result<()> {
        let mut unconfirmed = io::Cursor::new(DIRECT.to_vec());
        assert!(
            !accept_preface(&mut unconfirmed, Mode::Pair, [0; 16], true, false).unwrap_or(false)
        );
        assert_eq!(&unconfirmed.into_inner()[8..], ACCEPTED);

        let mut wrong_mode = io::Cursor::new(DIRECT.to_vec());
        assert!(!accept_preface(
            &mut wrong_mode,
            Mode::Benchmark,
            [0; 16],
            true,
            false
        )?);
        assert_eq!(wrong_mode.into_inner(), DIRECT);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn direct_pairing_uses_a_single_known_peer_on_the_cable() {
        let ipv4 = Address {
            ip: "169.254.40.1".parse().unwrap(),
            prefix: 16,
            index: 7,
        };
        let ipv6 = Address {
            ip: "fe80::3".parse().unwrap(),
            prefix: 64,
            index: 7,
        };
        let neighbors = r#"[
            {"dst":"169.254.40.2","lladdr":"02:00:00:00:00:01","state":["STALE"]},
            {"dst":"fe80::2","lladdr":"02:00:00:00:00:01","state":["REACHABLE"]},
            {"dst":"169.254.40.3","state":["INCOMPLETE"]},
            {"dst":"192.168.1.1","lladdr":"02:00:00:00:00:02","state":["REACHABLE"]}
        ]"#;
        assert_eq!(
            direct_peers(neighbors, [ipv6, ipv4].into_iter()),
            vec![
                (ipv4, "169.254.40.2".parse().unwrap()),
                (ipv6, "fe80::2".parse().unwrap()),
            ]
        );

        let ambiguous = r#"[
            {"dst":"169.254.40.2","lladdr":"02:00:00:00:00:01","state":["REACHABLE"]},
            {"dst":"fe80::2","lladdr":"02:00:00:00:00:02","state":["REACHABLE"]}
        ]"#;
        assert!(direct_peers(ambiguous, [ipv6, ipv4].into_iter()).is_empty());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn busy_pairing_ports_can_be_retried_or_canceled() -> Result<()> {
        let interface = if cfg!(target_os = "linux") {
            c"lo"
        } else {
            c"lo0"
        };
        let index = unsafe { libc::if_nametoindex(interface.as_ptr()) };
        assert_ne!(index, 0);
        let address = Address {
            ip: Ipv4Addr::LOCALHOST.into(),
            prefix: 8,
            index,
        };
        for should_cancel in [false, true] {
            let owner = Endpoint::new(address, 0)?;
            let port = owner.listener.local_addr()?.port();
            let cancel = AtomicBool::new(false);
            let (notify, waiting) = mpsc::channel();
            let (finish, finished) = mpsc::channel();
            let cancel_flag = &cancel;
            thread::scope(|scope| -> Result<()> {
                scope.spawn(move || {
                    let endpoints =
                        pairing_endpoints("test cable", &[address], port, cancel_flag, |status| {
                            if let ConnectStatus::PortBusy(message) = status {
                                let _ = notify.send(message);
                            }
                        });
                    let _ = finish.send(endpoints);
                });
                let notice = waiting.recv_timeout(Duration::from_secs(3));
                if notice.is_err() || should_cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
                let notice =
                    notice.context("The second pairing attempt did not report a busy port")?;
                assert!(notice.contains(&port.to_string()));

                // Keep the first session's listener alive in the cancel case.
                let owner = should_cancel.then_some(owner);
                let result = finished.recv_timeout(Duration::from_secs(3));
                cancel.store(true, Ordering::Relaxed);
                let result = result.context("The waiting pairing attempt did not finish")?;
                if let Some(owner) = owner {
                    assert_eq!(result.err().unwrap().to_string(), "Pairing canceled");
                    assert!(TcpStream::connect(owner.listener.local_addr()?).is_ok());
                } else {
                    assert_eq!(result?[0].listener.local_addr()?.port(), port);
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_accept_inherits_the_listener_device_binding() {
        // The loopback interface is always present in the Linux network namespace.
        let index = unsafe { libc::if_nametoindex(c"lo".as_ptr()) };
        assert_ne!(index, 0);
        let address = Address {
            ip: Ipv4Addr::LOCALHOST.into(),
            prefix: 8,
            index,
        };
        let listener = socket(address, Type::STREAM, Protocol::TCP).unwrap();
        listener.bind(&address.socket(0).into()).unwrap();
        listener.listen(1).unwrap();
        let listener = TcpListener::from(listener);
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        assert!(pin_accepted(&accepted, address).is_ok());
        assert!(
            pin_accepted(
                &accepted,
                Address {
                    index: 0,
                    ..address
                }
            )
            .is_err()
        );
    }

    #[test]
    fn windows_uses_only_address_families_with_strong_host_receive() {
        let scan = parse_windows(r#"{
            "devices":["Apple USB device VID_05AC&PID_1902"],
            "adapters":[{"name":"Ethernet 3","thunderbolt":false,"driver":"AppleNcm.sys","up":true,"index":13,
              "addresses":[
                {"ip":"169.254.2.2","prefix":16,"weak_host_receive":"Enabled"},
                {"ip":"192.168.50.3","prefix":24,"weak_host_receive":""},
                {"ip":"fe80::1%14","prefix":64,"weak_host_receive":"Disabled"}
              ]}]
        }"#).unwrap();
        assert_eq!(scan.cables[0].view().address, "fe80::1");
        let Selection {
            name, addresses, ..
        } = select(&scan, &Options::default()).unwrap();
        assert_eq!(name, "Ethernet 3");
        assert_eq!(
            addresses[0].socket(SESSION_PORT).to_string(),
            "[fe80::1%14]:48393"
        );
        let ipv4 = Options {
            interface: None,
            peer: Some("169.254.2.1".into()),
        };
        assert!(select(&scan, &ipv4).is_err());
    }
}
