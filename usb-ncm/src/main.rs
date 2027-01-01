//! Temporary CDC-NCM host for Apple silicon Macs on Linux. The kernel's USB
//! and TAP file descriptors own the entire lifetime of the connection.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "linux", test))]
mod ntb;
#[cfg(target_os = "linux")]
mod safety;
#[cfg(target_os = "linux")]
mod speed;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "Non-Linux helper tests only use the packet filter constants"
    )
)]
mod wire;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Run usb-ncm on Ubuntu. The Mac uses its built-in networking.");
    std::process::exit(1);
}
