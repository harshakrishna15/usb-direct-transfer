use crate::ntb::{self, Format};
use anyhow::{Context, Result, ensure};
use clap::Parser;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    process::Command,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};

#[path = "usb.rs"]
mod usb;
use usb::{Mac, Usb};

#[derive(Parser)]
#[command(about = "Run a temporary Apple USB networking adapter on Linux")]
struct Args {
    /// Inspect USB descriptors without claiming the device or creating a link.
    #[arg(long)]
    check: bool,
    /// Stop after this many seconds. Otherwise stop on Ctrl+C or unplug.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=86400))]
    seconds: Option<u64>,
    /// Use the second NCM pair (interface 2) instead of the first (0).
    #[arg(long)]
    second: bool,
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Relaxed);
}

fn check_call(status: i32) -> io::Result<()> {
    if status < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn adapter(mac: &Mac, address: &str) -> Result<(File, String)> {
    let tap = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/net/tun")
        .context("Opening Linux TAP")?;
    // SAFETY: a zeroed Linux ifreq is valid for TUNSETIFF. The kernel
    // chooses a fresh name and removes this adapter when the fd closes.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (out, &b) in req.ifr_name.iter_mut().zip(b"udtusb%d") {
        *out = b as libc::c_char;
    }
    req.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_TUN_EXCL) as i16;
    // SAFETY: the kernel reads and writes the ifreq for this synchronous call.
    check_call(unsafe { libc::ioctl(tap.as_raw_fd(), libc::TUNSETIFF, &mut req) })
        .context("Creating temporary network adapter")?;
    let name: String = req
        .ifr_name
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8 as char)
        .collect();
    let alias = format!(
        "usb-direct-transfer:{}:{}:{}",
        mac.port, mac.number, mac.control
    );
    let status = Command::new("/usr/sbin/ip")
        .env_clear()
        .args([
            "link", "set", "dev", &name, "address", address, "mtu", "1500", "alias", &alias, "up",
        ])
        .status()
        .context("Starting iproute2")?;
    ensure!(status.success(), "Could not bring up {name}");
    Ok((tap, name))
}

fn drop_privileges() -> io::Result<()> {
    // SAFETY: called once, before any threads start. Retain only the open
    // USB and TAP handles. Never regain root through a setuid executable.
    unsafe {
        check_call(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
        check_call(libc::setgroups(0, std::ptr::null()))?;
        check_call(libc::setresgid(65534, 65534, 65534))?;
        check_call(libc::setresuid(65534, 65534, 65534))
    }
}

fn transmit(
    mut tap: &File,
    usb: &Usb,
    format: &Format,
    packet: usize,
    sent: &AtomicU64,
) -> Result<()> {
    let mut buf = vec![0; format.tx_size];
    let mut sequence = 0u16;
    let mut poll = libc::pollfd {
        fd: tap.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    while !STOP.load(Relaxed) {
        // SAFETY: poll references a single initialized descriptor.
        let n = unsafe { libc::poll(&mut poll, 1, 200) };
        if n == 0 || (n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted) {
            continue;
        }
        check_call(n)?;
        ensure!(poll.revents & libc::POLLIN != 0, "TAP adapter closed");
        let size = format.encode(&mut buf, sequence, packet, |frame| match tap.read(frame) {
            Ok(n) if ntb::permitted(&frame[..n]) => Ok(n),
            Ok(_) => Ok(0),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
            Err(e) => Err(e),
        })?;
        if size == 0 {
            continue;
        }
        ensure!(
            usb.bulk(false, &mut buf[..size]).context("USB transmit")? == size,
            "Short NCM write"
        );
        sent.fetch_add(size as u64, Relaxed);
        sequence = sequence.wrapping_add(1);
    }
    Ok(())
}

fn receive(
    mut tap: &File,
    usb: &Usb,
    format: &Format,
    sent: &AtomicU64,
    seconds: Option<u64>,
) -> Result<()> {
    let mut buf = vec![0; format.rx_size];
    let mut received = 0u64;
    let mut delivered = 0u64;
    let start = Instant::now();
    let mut last = start;
    while !STOP.load(Relaxed) && seconds.is_none_or(|s| start.elapsed().as_secs() < s) {
        let n = match usb.bulk(true, &mut buf) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                0
            }
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => {
                println!("Mac disconnected.");
                break;
            }
            Err(e) => return Err(e).context("USB receive"),
        };
        if n > 0 {
            received += n as u64;
            ntb::decode(&buf[..n], |frame| {
                if ntb::permitted(frame) {
                    match tap.write(frame) {
                        Ok(written) => {
                            ensure!(written == frame.len(), "Short TAP write");
                            delivered += 1;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(())
            })?;
        }
        if last.elapsed() >= Duration::from_secs(10) {
            println!(
                "USB bytes sent {}, received {received}, delivered {delivered} local frames",
                sent.load(Relaxed)
            );
            last = Instant::now();
        }
    }
    println!(
        "USB totals: {} bytes sent, {received} received, {delivered} local frames delivered",
        sent.load(Relaxed)
    );
    Ok(())
}

pub fn run() -> Result<()> {
    let args = Args::parse();
    let mac = Mac::detect(if args.second { 2 } else { 0 })?;
    println!(
        "Apple 05ac:{} on {} at {} Mbit/s, NCM interfaces {} and {}",
        mac.product,
        mac.port,
        mac.speed,
        mac.control,
        mac.control + 1
    );
    if args.check {
        return Ok(());
    }
    // SAFETY: geteuid has no arguments. Signal handlers only store an atomic flag.
    unsafe {
        ensure!(
            libc::geteuid() == 0,
            "Use sudo to open the USB device and create the temporary TAP adapter."
        );
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(sig, stop as *const () as libc::sighandler_t);
        }
    }
    let usb = mac.open()?;
    let address = usb.address(&mac)?;
    let (tap, name) = adapter(&mac, &address)?;
    drop_privileges().context("Dropping administrator privileges")?;
    let format = usb.configure(&mac)?;
    println!(
        "{name} active. USB NCM RX {} TX {} bytes. Stop with Ctrl+C or unplug the cable.",
        format.rx_size, format.tx_size
    );
    let sent = AtomicU64::new(0);
    thread::scope(|scope| {
        let sender = scope.spawn(|| {
            let result = transmit(&tap, &usb, &format, mac.packet, &sent);
            STOP.store(true, Relaxed);
            result
        });
        let result = receive(&tap, &usb, &format, &sent, args.seconds);
        STOP.store(true, Relaxed);
        sender.join().expect("USB sender stopped")?;
        result
    })
}
