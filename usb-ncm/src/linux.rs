use crate::ntb::{self, Format, Traffic};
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
use usb::Mac;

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
    /// App-managed session. Match this port and device number and stop on stdin EOF.
    #[arg(long, value_name = "PORT:NUMBER", conflicts_with = "second")]
    desktop: Option<String>,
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

// pkexec preserves stdin. The app owns the only write end of this pipe.
// Closing it works after the UID change and even if the app crashes. Never
// claim a device if the user canceled while the approval dialog was open.
fn owner_disconnected(fd: libc::c_int) -> io::Result<bool> {
    let mut owner = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one initialized descriptor, borrowed only for this call.
    check_call(unsafe { libc::poll(&mut owner, 1, 0) })?;
    Ok(owner.revents != 0)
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
    mut write_usb: impl FnMut(&mut [u8]) -> io::Result<usize>,
    format: &Format,
    packet: usize,
    sent: &AtomicU64,
    stopping: &AtomicBool,
    traffic: Traffic,
) -> Result<()> {
    let mut buf = vec![0; format.tx_size];
    let mut sequence = 0u16;
    let mut poll = libc::pollfd {
        fd: tap.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    while !stopping.load(Relaxed) {
        // SAFETY: poll references a single initialized descriptor.
        let n = unsafe { libc::poll(&mut poll, 1, 200) };
        if n == 0 || (n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted) {
            continue;
        }
        check_call(n)?;
        if stopping.load(Relaxed) {
            break;
        }
        ensure!(poll.revents & libc::POLLIN != 0, "TAP adapter closed");
        let size = format.encode(&mut buf, sequence, packet, |frame| match tap.read(frame) {
            Ok(n) if ntb::permitted(&frame[..n], ntb::Direction::ToMac, traffic) => Ok(n),
            Ok(_) => Ok(0),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
            Err(e) => Err(e),
        })?;
        if size == 0 || stopping.load(Relaxed) {
            continue;
        }
        // Never retry a short block. It can include more than one frame.
        let written = write_usb(&mut buf[..size]).context("USB transmit")?;
        ensure!(written == size, "Short NCM write");
        sent.fetch_add(size as u64, Relaxed);
        sequence = sequence.wrapping_add(1);
    }
    Ok(())
}

fn receive(
    mut tap: &File,
    mut read_usb: impl FnMut(&mut [u8]) -> io::Result<usize>,
    format: &Format,
    sent: &AtomicU64,
    seconds: Option<u64>,
    stopping: &AtomicBool,
    traffic: Traffic,
) -> Result<(u64, u64)> {
    let mut buf = vec![0; format.rx_size];
    let mut received = 0u64;
    let mut delivered = 0u64;
    let start = Instant::now();
    let mut last = start;
    while !stopping.load(Relaxed) && seconds.is_none_or(|s| start.elapsed().as_secs() < s) {
        if traffic == Traffic::Desktop && owner_disconnected(libc::STDIN_FILENO)? {
            break;
        }
        let n = match read_usb(&mut buf) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                0
            }
            Err(e) => return Err(e).context("USB receive"),
        };
        if n > 0 {
            received += n as u64;
            let block = buf.get(..n).context("Invalid USB receive count")?;
            ntb::decode(block, |frame| {
                if !stopping.load(Relaxed)
                    && ntb::permitted(frame, ntb::Direction::FromMac, traffic)
                {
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
            writeln!(
                io::stdout(),
                "USB bytes sent {}, received {received}, delivered {delivered} local frames",
                sent.load(Relaxed)
            )?;
            last = Instant::now();
        }
    }
    Ok((received, delivered))
}

// Either endpoint can report removal first. Always stop the other loop before
// joining, even if a worker unwinds. Poll and both USB calls have finite waits.
struct StopOnExit<'a>(&'a AtomicBool);

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

fn forward(
    stopping: &AtomicBool,
    transmit: impl FnOnce() -> Result<()> + Send,
    receive: impl FnOnce() -> Result<(u64, u64)>,
) -> Result<Option<(u64, u64)>> {
    fn until_removed<T>(result: Result<T>) -> Result<Option<T>> {
        match result {
            Err(e) if e.downcast_ref::<io::Error>().is_some_and(usb::removed) => Ok(None),
            other => other.map(Some),
        }
    }

    thread::scope(|scope| {
        let sender = thread::Builder::new()
            .name("usb-tx".into())
            .spawn_scoped(scope, || {
                let _stop = StopOnExit(stopping);
                transmit()
            })?;
        let rx = {
            let _stop = StopOnExit(stopping);
            receive()
        };
        let tx = sender
            .join()
            .map_err(|_| anyhow::anyhow!("USB transmit worker failed"))?;
        // Do not hide an independent I/O error behind a simultaneous unplug.
        Ok(until_removed(tx)?.and(until_removed(rx)?))
    })
}

pub fn run() -> Result<()> {
    let args = Args::parse();
    let mac = Mac::detect(if args.second { 2 } else { 0 })?;
    let traffic = if let Some(expected) = args.desktop {
        ensure!(
            expected == format!("{}:{}", mac.port, mac.number),
            "The connected Mac changed. Reconnect the cable."
        );
        Traffic::Desktop
    } else {
        Traffic::File
    };
    writeln!(
        io::stdout(),
        "Apple 05ac:{} on {} at {} Mbit/s, NCM interfaces {} and {}",
        mac.product,
        mac.port,
        mac.speed,
        mac.control,
        mac.control + 1
    )?;
    if args.check {
        return Ok(());
    }
    if traffic == Traffic::Desktop {
        use std::os::unix::fs::FileTypeExt;
        ensure!(
            std::fs::metadata("/proc/self/fd/0")?.file_type().is_fifo(),
            "Desktop mode requires a control pipe from USB Direct Transfer."
        );
        if owner_disconnected(libc::STDIN_FILENO)? {
            return Ok(());
        }
    }
    // SAFETY: geteuid has no arguments. Signal handlers only store an atomic flag.
    unsafe {
        ensure!(
            libc::geteuid() == 0,
            "Use sudo to open the USB device and create the temporary TAP adapter."
        );
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::signal(sig, stop as *const () as libc::sighandler_t) == libc::SIG_ERR {
                return Err(io::Error::last_os_error()).context("Registering USB stop handler");
            }
        }
    }
    let mut usb = mac.open()?;
    let address = usb.address(&mac)?;
    if STOP.load(Relaxed) {
        return Ok(());
    }
    let (tap, name) = adapter(&mac, &address)?;
    drop_privileges().context("Dropping administrator privileges")?;
    if STOP.load(Relaxed) {
        return Ok(());
    }
    let format = usb.configure(&mac)?;
    writeln!(
        io::stdout(),
        "{name} active. USB NCM RX {} TX {} bytes. Stop with Ctrl+C or unplug the cable.",
        format.rx_size,
        format.tx_size
    )?;
    let sent = AtomicU64::new(0);
    let outcome = forward(
        &STOP,
        || {
            transmit(
                &tap,
                |data| usb.bulk(false, data),
                &format,
                mac.packet,
                &sent,
                &STOP,
                traffic,
            )
        },
        || {
            receive(
                &tap,
                |data| usb.bulk(true, data),
                &format,
                &sent,
                args.seconds,
                &STOP,
                traffic,
            )
        },
    );
    // Drop the nonpersistent TAP and the claimed USB interfaces before reporting.
    drop(tap);
    drop(usb);
    match outcome? {
        None => writeln!(
            io::stdout(),
            "Mac disconnected. USB link closed. Reconnect and start a new transfer."
        ),
        Some((received, delivered)) => writeln!(
            io::stdout(),
            "USB link closed. {} bytes sent, {received} received, {delivered} local frames delivered",
            sent.load(Relaxed)
        ),
    }?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::OwnedFd, unix::net::UnixDatagram};

    #[test]
    fn closing_the_app_control_pipe_stops_the_helper() {
        let (read, write) = io::pipe().unwrap();
        assert!(!owner_disconnected(read.as_raw_fd()).unwrap());
        drop(write);
        assert!(owner_disconnected(read.as_raw_fd()).unwrap());
    }

    // A datagram pair preserves TAP's one-frame-per-read semantics without root,
    // a real adapter or a Mac. The USB closures inject errors on either endpoint.
    fn fixture() -> (File, UnixDatagram, Format) {
        let (tap, peer) = UnixDatagram::pair().unwrap();
        tap.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        let params = [
            28, 0, 1, 0, 0, 64, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0, 0, 64, 0, 0, 4, 0, 0, 0, 4, 0, 1, 0,
        ];
        (
            File::from(OwnedFd::from(tap)),
            peer,
            Format::parse(&params).unwrap(),
        )
    }

    fn echo() -> [u8; 62] {
        let mut frame = [0; 62];
        frame[12..15].copy_from_slice(&[0x86, 0xdd, 0x60]);
        frame[19] = 8;
        frame[20] = 58;
        frame[22..24].copy_from_slice(&[0xfe, 0x80]);
        frame[38..40].copy_from_slice(&[0xfe, 0x80]);
        frame[54] = 128;
        frame
    }

    #[test]
    fn removal_during_upload_stops_idle_reader_without_resending() {
        for error in [libc::ENODEV, libc::ESHUTDOWN, libc::EIO, 0] {
            let (tap, peer, format) = fixture();
            let stop = AtomicBool::new(false);
            let sent = AtomicU64::new(0);
            let calls = AtomicU64::new(0);
            peer.send(&echo()).unwrap();
            let write = |data: &mut [u8]| {
                calls.fetch_add(1, Relaxed);
                if error == 0 {
                    Ok(data.len() - 1)
                } else {
                    Err(io::Error::from_raw_os_error(error))
                }
            };
            let idle = |_: &mut [u8]| {
                thread::sleep(Duration::from_millis(2));
                Err(io::ErrorKind::TimedOut.into())
            };
            let outcome = forward(
                &stop,
                || transmit(&tap, write, &format, 512, &sent, &stop, Traffic::File),
                || receive(&tap, idle, &format, &sent, Some(3), &stop, Traffic::File),
            );
            if matches!(error, libc::ENODEV | libc::ESHUTDOWN) {
                assert_eq!(outcome.unwrap(), None);
            } else {
                assert!(outcome.is_err());
            }
            assert!(stop.load(Relaxed));
            assert_eq!(sent.load(Relaxed), 0);
            assert_eq!(calls.load(Relaxed), 1);
        }
    }

    #[test]
    fn removal_or_truncation_during_download_never_delivers_a_partial_frame() {
        for error in [libc::ENODEV, libc::ESHUTDOWN, 0] {
            let (tap, peer, format) = fixture();
            let stop = AtomicBool::new(false);
            let sent = AtomicU64::new(0);
            let mut step = 0;
            let read = |data: &mut [u8]| {
                step += 1;
                match step {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => Err(io::ErrorKind::TimedOut.into()),
                    3 => format.encode(data, 1, 512, |out| {
                        out[..62].copy_from_slice(&echo());
                        Ok(62)
                    }),
                    4 if error == 0 => Ok(18), // last packet cut off mid-table
                    4 => Err(io::Error::from_raw_os_error(error)),
                    _ => panic!("continued reading after failure"),
                }
            };
            let outcome = forward(
                &stop,
                || {
                    transmit(
                        &tap,
                        |_| panic!("unexpected upload"),
                        &format,
                        512,
                        &sent,
                        &stop,
                        Traffic::File,
                    )
                },
                || receive(&tap, read, &format, &sent, Some(3), &stop, Traffic::File),
            );
            if error == 0 {
                assert!(outcome.is_err());
            } else {
                assert_eq!(outcome.unwrap(), None);
            }
            assert!(stop.load(Relaxed));
            assert_eq!(step, 4);
            let mut frame = [0; 62];
            assert_eq!(peer.recv(&mut frame).unwrap(), 62);
            assert_eq!(frame, echo());
            assert_eq!(
                peer.recv(&mut frame).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn stop_while_a_read_is_pending_discards_late_data() {
        let (tap, peer, format) = fixture();
        let stop = AtomicBool::new(false);
        let sent = AtomicU64::new(0);
        let read = |data: &mut [u8]| {
            stop.store(true, Relaxed);
            format.encode(data, 1, 512, |out| {
                out[..62].copy_from_slice(&echo());
                Ok(62)
            })
        };
        let (_, delivered) =
            receive(&tap, read, &format, &sent, None, &stop, Traffic::File).unwrap();
        assert_eq!(delivered, 0);
        assert_eq!(
            peer.recv(&mut [0; 62]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn unplug_cannot_mask_a_simultaneous_io_failure() {
        let stop = AtomicBool::new(false);
        let error = forward(
            &stop,
            || Err(io::Error::from_raw_os_error(libc::ENODEV).into()),
            || Err(io::Error::from_raw_os_error(libc::EIO).into()),
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::EIO)
        );
    }
}
