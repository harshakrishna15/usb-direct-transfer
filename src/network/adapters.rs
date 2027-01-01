//! Platform-specific adapter discovery and carrier checks.
#[cfg(any(target_os = "linux", all(test, unix)))]
use super::MAC_USB_PRODUCT_IDS;
use super::{Address, Cable, Scan, Transport, usable};
#[cfg(target_os = "linux")]
use super::{Endpoint, usb_helper};
use anyhow::{Context, Result, ensure};
#[cfg(any(target_os = "linux", windows, test))]
use std::net::IpAddr;
use std::process::Command;

#[cfg(target_os = "macos")]
pub(super) fn link_checker(
    name: String,
    address: Address,
) -> Result<impl Fn() -> bool + Send + 'static> {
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
pub(super) fn link_checker(
    _name: String,
    address: Address,
) -> Result<impl Fn() -> bool + Send + 'static> {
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
pub(super) fn link_checker(
    name: String,
    address: Address,
) -> Result<impl Fn() -> bool + Send + 'static> {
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
pub(super) fn link_checker(
    _name: String,
    _address: Address,
) -> Result<impl Fn() -> bool + Send + 'static> {
    Ok(|| false)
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
pub(super) fn scan() -> Result<Scan> {
    let mut ifconfig = Command::new("/sbin/ifconfig");
    ifconfig.args(["-a", "-v"]).env("LC_ALL", "C");
    let ifconfig = command(ifconfig, "ifconfig")?;
    let mut ioreg = Command::new("/usr/sbin/ioreg");
    ioreg.arg("-w0");
    let ioreg = command(ioreg, "ioreg")?;
    Ok(parse_mac(&ifconfig, &ioreg))
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn parse_mac(ifconfig: &str, ioreg: &str) -> Scan {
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
pub(super) fn scan() -> Result<Scan> {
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
pub(super) fn parse_windows(output: &str) -> Result<Scan> {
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
pub(super) fn scan() -> Result<Scan> {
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
pub(super) fn linux_direct_peers(name: &str, endpoints: &[Endpoint]) -> Vec<(Address, IpAddr)> {
    let mut ip = linux_ip();
    ip.args(["-j", "neigh", "show", "dev", name]);
    let Ok(output) = command(ip, "ip neigh") else {
        return Vec::new();
    };
    direct_peers(&output, endpoints.iter().map(|endpoint| endpoint.address))
}

#[cfg(target_os = "linux")]
pub(super) fn direct_peers(
    output: &str,
    addresses: impl Iterator<Item = Address>,
) -> Vec<(Address, IpAddr)> {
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
pub(super) struct LinuxLink {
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
pub(super) fn scan_linux(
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
pub(super) fn scan() -> Result<Scan> {
    anyhow::bail!("Direct cable adapter detection is unavailable on this OS")
}
