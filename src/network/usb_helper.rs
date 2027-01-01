//! The normal desktop process owns the USB helper through a single pipe.
//! Only a pairing request can get here. Scans and diagnostics are read-only.
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
};

#[derive(Debug)]
pub(super) struct Candidate {
    pub key: String,
    pub available: bool,
    pub blocked: Option<String>,
}

impl Candidate {
    // Called only for an Apple vendor/product pair recognized by scan_linux.
    pub fn inspect(device: &Path) -> Option<Self> {
        let port = device.file_name()?.to_str()?;
        if !port.contains('-')
            || !port
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        {
            return None;
        }
        let number = fs::read_to_string(device.join("devnum"))
            .ok()?
            .trim()
            .parse::<u8>()
            .ok()?;
        let available = fs::read_to_string(device.join("bConfigurationValue"))
            .is_ok_and(|value| value.trim() == "1")
            && [0, 1].iter().all(|n| {
                let interface = device.join(format!("{port}:1.{n}"));
                interface.is_dir() && !interface.join("driver").is_symlink()
            });
        Some(Self {
            key: format!("{port}:{number}"),
            available,
            blocked: super::safety::UsbPort::inspect(device)
                .err()
                .map(|error| format!("{error:#}")),
        })
    }
}

pub(super) struct Helper {
    pub key: String,
    child: Option<Child>,
}

impl Helper {
    pub fn start(key: &str) -> Result<Self> {
        let exe = std::env::current_exe().context("Locating USB Direct Transfer")?;
        let helper = exe.with_file_name("usb-ncm");
        // Never search PATH, run a shell or build anything as an administrator.
        let metadata = fs::symlink_metadata(&helper)
            .context("The USB helper is missing. Keep usb-ncm next to USB Direct Transfer.")?;
        ensure!(
            metadata.is_file()
                && metadata.mode() & 0o002 == 0
                && metadata.uid() == fs::metadata(&exe)?.uid(),
            "The USB helper must be a regular file from the same installation as the app."
        );
        let check = Command::new(&helper)
            .args(["--check", "--desktop", key])
            .output()
            .context("Checking the USB helper")?;
        ensure!(
            check.status.success(),
            "USB setup failed before authorization. {}",
            String::from_utf8_lossy(&check.stderr).trim()
        );
        let mut command = Command::new("/usr/bin/pkexec");
        command.arg("--disable-internal-agent").arg(helper);
        Self::spawn(command, key)
    }

    pub(super) fn spawn(mut command: Command, key: &str) -> Result<Self> {
        let child = command
            .args(["--desktop", key])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context(
                "Ubuntu could not request USB access. Check that polkit and pkexec are installed.",
            )?;
        Ok(Self {
            key: key.into(),
            child: Some(child),
        })
    }

    pub fn check(&mut self) -> Result<()> {
        let child = self.child.as_mut().unwrap();
        let Some(exit) = child.try_wait().context("Checking the USB helper")? else {
            return Ok(());
        };
        match exit.code() {
            Some(126) => bail!("USB access was canceled. Choose Connect to try again."),
            Some(127) => bail!(
                "Ubuntu could not authorize USB access. Use a desktop session with a polkit authentication agent, then choose Connect to try again."
            ),
            Some(0) => bail!("The USB cable disconnected. Plug it in again to reconnect."),
            _ => {
                let mut detail = String::new();
                if let Some(stderr) = child.stderr.take() {
                    let _ = stderr.take(1024).read_to_string(&mut detail);
                }
                bail!("USB setup stopped ({exit}). {}", detail.trim())
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // EOF is sufficient even when pkexec is still awaiting approval.
            // Reap in the background so cancellation never blocks the UI.
            drop(child.stdin.take());
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = thread::Builder::new()
                    .name("usb-cleanup".into())
                    .spawn(move || child.wait());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::safety::UsbPort;

    fn mac() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let device = root.path().join("3-4");
        fs::create_dir_all(device.join("port/peer")).unwrap();
        fs::create_dir_all(device.join("port/connector")).unwrap();
        fs::write(device.join("devnum"), "11\n").unwrap();
        fs::write(device.join("authorized"), "1\n").unwrap();
        (root, device)
    }

    #[test]
    fn only_direct_authorized_devices_qualify_and_replacement_ends_monitoring() {
        let (root, device) = mac();
        let port = UsbPort::inspect(&device).unwrap();
        assert!(!port.monitored());
        assert!(port.description().contains("unavailable"));
        assert!(port.description().contains("unknown"));
        assert!(Candidate::inspect(&device).unwrap().blocked.is_none());
        fs::write(device.join("devnum"), "12").unwrap();
        assert!(port.check().is_err());
        fs::write(device.join("authorized"), "0").unwrap();
        assert!(
            Candidate::inspect(&device)
                .unwrap()
                .blocked
                .unwrap()
                .contains("authorized")
        );
        fs::write(device.join("authorized"), "1").unwrap();
        let hub = root.path().join("3-4.1");
        fs::rename(&device, &hub).unwrap();
        assert!(
            Candidate::inspect(&hub)
                .unwrap()
                .blocked
                .unwrap()
                .contains("hub")
        );
    }

    #[test]
    fn both_power_directions_are_valid_but_an_incompatible_data_role_is_blocked() {
        let (_root, device) = mac();
        let connector = device.join("port/connector");
        fs::write(connector.join("data_role"), "[host] device\n").unwrap();
        for (role, expected) in [("[source] sink", "supply"), ("source [sink]", "receive")] {
            fs::write(connector.join("power_role"), role).unwrap();
            let port = UsbPort::inspect(&device).unwrap();
            assert!(port.description().contains(expected));
            assert_eq!(
                fs::read_to_string(connector.join("power_role")).unwrap(),
                role
            );
            fs::write(connector.join("data_role"), "host").unwrap();
            port.check().unwrap();
            fs::write(connector.join("data_role"), "host [device]").unwrap();
            assert!(port.check().is_err());
            assert!(UsbPort::inspect(&device).is_err());
            fs::write(connector.join("data_role"), "[host] device").unwrap();
        }
    }

    #[test]
    fn both_logical_ports_are_checked_and_only_this_connector_matters() {
        let (root, device) = mac();
        let other = root.path().join("3-5/port");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("over_current_count"), "1").unwrap();
        for path in ["port/over_current_count", "port/peer/over_current_count"] {
            let counter = device.join(path);
            fs::write(&counter, "0\n").unwrap();
            let port = UsbPort::inspect(&device).unwrap();
            assert!(port.monitored());
            port.check().unwrap();
            for value in ["1", "4294967295", "-1", "?", ""] {
                fs::write(&counter, value).unwrap();
                assert!(port.check().is_err());
                assert!(UsbPort::inspect(&device).is_err());
                assert_eq!(fs::read_to_string(&counter).unwrap(), value);
            }
            fs::remove_file(&counter).unwrap();
            assert!(port.check().is_err());
            fs::write(&counter, "0").unwrap();
        }
    }

    #[test]
    fn decline_and_missing_authentication_agent_are_distinct_errors() {
        for (code, message) in [(126, "canceled"), (127, "polkit"), (1, "test setup error")] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &format!("echo 'test setup error' >&2; exit {code}")]);
            let mut helper = Helper::spawn(command, "3-4:11").unwrap();
            helper.child.as_mut().unwrap().wait().unwrap();
            assert!(helper.check().unwrap_err().to_string().contains(message));
        }
    }
}
