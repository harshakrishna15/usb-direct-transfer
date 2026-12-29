//! Temporary CDC-NCM host for Apple silicon Macs on Linux. The kernel's USB
//! and TAP file descriptors own the entire lifetime of the connection.

#[cfg(target_os = "linux")]
#[path = "usb-ncm/linux.rs"]
mod linux;
#[cfg(any(target_os = "linux", test))]
#[path = "usb-ncm/ntb.rs"]
mod ntb;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("usb-ncm runs on the Linux host. Use usb-transfer on the Mac.");
    std::process::exit(1);
}
