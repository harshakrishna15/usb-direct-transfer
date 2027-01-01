#[cfg(target_os = "linux")]
use super::adapters::direct_peers;
#[cfg(unix)]
use super::adapters::scan_linux;
use super::adapters::{parse_mac, parse_windows};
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
    assert!(!accept_preface(&mut unconfirmed, Mode::Pair, [0; 16], true, false).unwrap_or(false));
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
            let notice = notice.context("The second pairing attempt did not report a busy port")?;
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
