//! Shared by the app's discovery sockets and the standalone helper's filter.
use std::net::Ipv6Addr;

pub const SESSION_PORT: u16 = 48393;
pub const DISCOVERY_PORT: u16 = 48394;
pub const DISCOVERY_V6: Ipv6Addr = Ipv6Addr::new(0xff12, 0, 0, 0, 0, 0, 0x8ce0, 0xe1bd);
pub const DISCOVERY: &[u8; 8] = b"UDT1HERE";
pub const BENCH_DISCOVERY: &[u8; 8] = b"UDB1HERE";
pub const MAC_USB_PRODUCT_IDS: [&str; 3] = ["1902", "1903", "1905"];
