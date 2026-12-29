//! Synchronous Linux usbfs requests. No driver detach, reset, configuration
//! switch, vendor commands or raw filesystem access to the Mac.
use super::ntb::Format;
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

const MAC_USB_PRODUCT_IDS: [&str; 3] = ["1902", "1903", "1905"];
const USB: u32 = b'U' as u32;

pub fn removed(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENODEV | libc::ESHUTDOWN))
}

// linux/usbdevice_fs.h. Each buffer is borrowed until the synchronous ioctl
// returns, including on timeout or unplug.
#[repr(C)]
struct Control {
    kind: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut u8,
}
#[repr(C)]
struct Bulk {
    ep: u32,
    length: u32,
    timeout: u32,
    data: *mut u8,
}

fn ioctl<T>(fd: &File, op: libc::Ioctl, arg: &mut T) -> io::Result<usize> {
    // SAFETY: all callers use the Linux UAPI type corresponding to op.
    let ret = unsafe { libc::ioctl(fd.as_raw_fd(), op, arg) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret as usize)
    }
}

pub struct Mac {
    pub port: String,
    pub product: String,
    pub speed: String,
    pub number: u8,
    pub control: u8,
    bus: u8,
    mac_string: u8,
    pub packet: usize,
    caps: u8,
    descriptors: Vec<u8>,
}

impl Mac {
    pub fn detect(control: u8) -> Result<Self> {
        let mut devices = Vec::new();
        for entry in fs::read_dir("/sys/bus/usb/devices")? {
            let path = entry?.path();
            let read = |field: &str| {
                fs::read_to_string(path.join(field))
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            };
            let product = read("idProduct");
            if read("idVendor") != "05ac" || !MAC_USB_PRODUCT_IDS.contains(&product.as_str()) {
                continue;
            }
            let port = path.file_name().unwrap().to_string_lossy().into_owned();
            ensure!(
                read("bConfigurationValue") == "1",
                "Unexpected USB configuration on {port}"
            );
            for n in [control, control + 1] {
                let driver = path.join(format!("{port}:1.{n}/driver"));
                ensure!(
                    !driver.is_symlink(),
                    "USB interface {n} on {port} is already in use. Check for a running usb-ncm helper or a kernel driver."
                );
            }
            let descriptors = fs::read(path.join("descriptors"))?;
            let (mac_string, packet, caps) = verify(&descriptors, control)?;
            devices.push(Self {
                port,
                product,
                speed: read("speed"),
                number: read("devnum").parse()?,
                bus: read("busnum").parse()?,
                control,
                mac_string,
                packet,
                caps,
                descriptors,
            });
        }
        ensure!(
            devices.len() == 1,
            "Connect exactly one unlocked Mac over USB. Found {}.",
            devices.len()
        );
        Ok(devices.remove(0))
    }

    pub fn open(&self) -> Result<Usb> {
        let path = format!("/dev/bus/usb/{:03}/{:03}", self.bus, self.number);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(Path::new(&path))
            .context("Opening the Mac USB device")?;
        // Recheck descriptors through the open handle in case the port changed.
        let mut actual = vec![0; self.descriptors.len()];
        file.read_exact(&mut actual)?;
        ensure!(
            actual == self.descriptors,
            "The USB device changed. Reconnect the Mac."
        );
        let mut mask = 3u32 << self.control;
        ioctl(&file, libc::_IOW::<u32>(USB, 30), &mut mask)
            .context("Limiting USB access to NCM")?;
        for n in [self.control, self.control + 1] {
            ioctl(&file, libc::_IOR::<u32>(USB, 15), &mut u32::from(n))
                .with_context(|| format!("Claiming USB interface {n}"))?;
        }
        Ok(Usb {
            file,
            control: self.control,
            active: AtomicBool::new(false),
        })
    }
}

// The two Apple NCM pairs use adjacent interfaces and symmetric bulk
// endpoints. Reject an unexpected layout rather than guessing endpoints.
fn verify(mut data: &[u8], control: u8) -> Result<(u8, usize, u8)> {
    let mut current = None;
    let mut mac = None;
    let mut caps = None;
    let mut union = false;
    let mut packets = [0; 2];
    while !data.is_empty() {
        let len = data[0] as usize;
        ensure!((2..=data.len()).contains(&len), "Malformed USB descriptor");
        let d = &data[..len];
        data = &data[len..];
        match d[1] {
            4 if len >= 9 => {
                current = if d[2] == control && d[3..8] == [0, 0, 2, 13, 0] {
                    Some(false)
                } else if d[2] == control + 1 && d[3..8] == [1, 2, 10, 0, 1] {
                    Some(true)
                } else {
                    None
                };
            }
            0x24 if current == Some(false) && len >= 4 => match d[2] {
                0x06 => union = d[3..] == [control, control + 1],
                0x0f if len == 13 && d[3] > 0 => mac = Some(d[3]),
                0x1a if len == 6 => caps = Some(d[5]),
                _ => {}
            },
            5 if current == Some(true)
                && len >= 7
                && d[3] == 2
                && d[2] & 0x7f == control / 2 + 1 =>
            {
                packets[(d[2] >> 7) as usize] = u16::from_le_bytes([d[4], d[5]]) as usize;
            }
            _ => {}
        }
    }
    ensure!(
        union && packets[0] == packets[1] && matches!(packets[0], 512 | 1024),
        "Expected paired Apple NCM bulk endpoints"
    );
    Ok((
        mac.context("Missing Ethernet address descriptor")?,
        packets[0],
        caps.context("Missing NCM descriptor")?,
    ))
}

pub struct Usb {
    file: File,
    control: u8,
    // Only undo a data interface setting we actually activated on a live handle.
    active: AtomicBool,
}

impl Usb {
    fn request(
        &self,
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
    ) -> io::Result<usize> {
        let mut ctl = Control {
            kind,
            request,
            value,
            index,
            length: data.len() as u16,
            timeout: 1500,
            data: data.as_mut_ptr(),
        };
        self.track(ioctl(&self.file, libc::_IOWR::<Control>(USB, 0), &mut ctl))
    }

    fn track(&self, result: io::Result<usize>) -> io::Result<usize> {
        if result.as_ref().is_err_and(removed) {
            self.active.store(false, Relaxed);
        }
        result
    }

    pub fn address(&self, mac: &Mac) -> Result<String> {
        let mut buf = [0u8; 64];
        let n = self
            .request(0x80, 6, 0x300 | u16::from(mac.mac_string), 0x409, &mut buf)
            .context("Reading the host Ethernet address")?;
        ensure!(
            n == 26 && buf[0..2] == [26, 3],
            "Unexpected USB Ethernet address"
        );
        let mut parts = Vec::new();
        for pair in buf[2..n].as_chunks::<4>().0 {
            ensure!(
                pair[0].is_ascii_hexdigit()
                    && pair[2].is_ascii_hexdigit()
                    && pair[1] == 0
                    && pair[3] == 0,
                "Invalid USB Ethernet address"
            );
            parts.push(format!("{}{}", pair[0] as char, pair[2] as char));
        }
        ensure!(
            u8::from_str_radix(&parts[0], 16)? & 1 == 0 && parts.iter().any(|p| p != "00"),
            "Expected a unicast Ethernet address"
        );
        Ok(parts.join(":"))
    }

    fn alternate(&self, setting: u32) -> io::Result<usize> {
        let mut fields = [u32::from(self.control) + 1, setting];
        ioctl(&self.file, libc::_IOR::<[u32; 2]>(USB, 4), &mut fields)
    }

    pub fn configure(&mut self, mac: &Mac) -> Result<Format> {
        let index = u16::from(self.control);
        self.alternate(0).context("Selecting idle NCM interface")?;
        let mut params = [0; 28];
        let n = self
            .request(0xa1, 0x80, 0, index, &mut params)
            .context("GET_NTB_PARAMETERS")?;
        ensure!(n == params.len(), "Incomplete NCM parameters");
        let format = Format::parse(&params)?;
        if mac.caps & 0x10 != 0 {
            self.request(0x21, 0x8a, 0, index, &mut [])
                .context("SET_CRC_MODE")?;
        }
        if format.can_select_format {
            self.request(0x21, 0x84, 0, index, &mut [])
                .context("SET_NTB_FORMAT")?;
        }
        let mut size = (format.rx_size as u32).to_le_bytes();
        let written = self
            .request(0x21, 0x86, 0, index, &mut size)
            .context("SET_NTB_INPUT_SIZE")?;
        ensure!(written == size.len(), "Incomplete NCM input size request");
        self.alternate(1).context("Activating NCM data interface")?;
        *self.active.get_mut() = true;
        if mac.caps & 1 != 0 {
            // Directed, broadcast and multicast for IPv6 discovery.
            self.request(0x21, 0x43, 0x0e, index, &mut [])
                .context("SET_ETHERNET_PACKET_FILTER")?;
        }
        Ok(format)
    }

    pub fn bulk(&self, receive: bool, data: &mut [u8]) -> io::Result<usize> {
        if !self.active.load(Relaxed) {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        let ep = u32::from(self.control / 2 + 1) | if receive { 0x80 } else { 0 };
        let mut transfer = Bulk {
            ep,
            length: data.len() as u32,
            timeout: if receive { 300 } else { 2000 },
            data: data.as_mut_ptr(),
        };
        self.track(ioctl(
            &self.file,
            libc::_IOWR::<Bulk>(USB, 2),
            &mut transfer,
        ))
    }
}

impl Drop for Usb {
    fn drop(&mut self) {
        if *self.active.get_mut() {
            let _ = self.alternate(0);
        }
        // Closing the usbfs handle releases both claims, even on unplug.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losing_the_device_invalidates_both_directions_for_the_rest_of_the_run() {
        for code in [libc::ENODEV, libc::ESHUTDOWN] {
            // A non-USB file would return ENOTTY if bulk attempted another ioctl.
            let usb = Usb {
                file: File::open("/dev/null").unwrap(),
                control: 0,
                active: AtomicBool::new(true),
            };
            let _ = usb.track(Err(io::ErrorKind::TimedOut.into()));
            assert!(usb.active.load(Relaxed));
            let _ = usb.track(Err(io::Error::from_raw_os_error(code)));
            let _ = usb.track(Ok(64)); // a late completion cannot restore the old session
            assert!(!usb.active.load(Relaxed));
            for receive in [false, true] {
                let error = usb.bulk(receive, &mut [0; 64]).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::ENODEV));
            }
        }
    }

    #[test]
    fn require_a_matching_union_and_both_bulk_endpoints() {
        let mut descriptors = vec![
            9, 4, 0, 0, 0, 2, 13, 0, 6, 5, 36, 6, 0, 1, 13, 36, 15, 5, 0, 0, 0, 0, 142, 62, 0, 0,
            0, 6, 36, 26, 0, 1, 187, 9, 4, 1, 1, 2, 10, 0, 1, 10, 7, 5, 129, 2, 0, 2, 0, 7, 5, 1,
            2, 0, 2, 0,
        ];
        assert_eq!(verify(&descriptors, 0).unwrap(), (5, 512, 187));
        assert!(verify(&descriptors, 2).is_err());
        for i in 0..descriptors.len() {
            assert!(verify(&descriptors[..i], 0).is_err());
        }
        for i in [0, 5, 6, 13, 29, 36, 44, 45, 51, 52] {
            let original = descriptors[i];
            descriptors[i] = 0;
            assert!(
                verify(&descriptors, 0).is_err(),
                "accepted invalid byte at {i}"
            );
            descriptors[i] = original;
        }
    }
}
