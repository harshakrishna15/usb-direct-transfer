//! Shared by the app's discovery sockets and the standalone helper's filter.
use std::net::Ipv6Addr;

pub const SESSION_PORT: u16 = 48393;
pub const DISCOVERY_PORT: u16 = 48394;
pub const DISCOVERY_V6: Ipv6Addr = Ipv6Addr::new(0xff12, 0, 0, 0, 0, 0, 0x8ce0, 0xe1bd);
pub const DISCOVERY: &[u8; 8] = b"UDT1HERE";
pub const BENCH_DISCOVERY: &[u8; 8] = b"UDB1HERE";
pub const MAC_USB_PRODUCT_IDS: [&str; 3] = ["1902", "1903", "1905"];
pub const CABLE_GUIDANCE: &str = "Use a dry, undamaged USB-C to USB-C data cable directly between computers. Never use a passive USB-A to USB-A cable, splitter or power injector. Stop if a connector gets unusually hot. This app cannot verify wiring or turn off USB power.";
