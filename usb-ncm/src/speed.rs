//! Negotiated SuperSpeed rates reported for the attached device in sysfs.
//! The desktop app and the USB helper must agree on these values. A cable
//! rating or the maximum speed of a root hub does not identify a live link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Usb3Speed {
    Gbps5 = 5000,
    Gbps10 = 10000,
    Gbps20 = 20000,
}

impl Usb3Speed {
    pub fn from_mbps(mbps: u16) -> Option<Self> {
        match mbps {
            5000 => Some(Self::Gbps5),
            10000 => Some(Self::Gbps10),
            20000 => Some(Self::Gbps20),
            _ => None,
        }
    }
}
