//! Read-only Linux checks shared by the USB helper and the network client.
//! Only use attributes tied to this device. A battery, charger or Type-C port
//! found elsewhere on the machine tells us nothing about this connection.
use anyhow::{Context, Result, ensure};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct UsbPort {
    device: PathBuf,
    port: PathBuf,
    pub number: u8,
    counters: [bool; 2],
}

fn optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(value) => Ok(Some(value.trim().to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Cannot inspect {}", path.display())),
    }
}

// Dual-role ports put the active role in brackets, e.g. "host [device]".
fn active_role(value: &str) -> Option<&str> {
    if let Some((_, rest)) = value.split_once('[') {
        return rest.split_once(']').map(|(role, _)| role);
    }
    (!value.contains(char::is_whitespace)).then_some(value)
}

impl UsbPort {
    pub fn inspect(device: &Path) -> Result<Self> {
        let name = device
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        // Linux names root-attached devices BUS-PORT and hub paths BUS-PORT.PORT.
        ensure!(
            name.split_once('-')
                .is_some_and(|(bus, port)| bus.parse::<u8>().is_ok_and(|n| n > 0)
                    && port.parse::<u8>().is_ok_and(|n| n > 0)),
            "USB path {name} is not direct. Connect the computers without a hub or dock."
        );
        let number = fs::read_to_string(device.join("devnum"))
            .context("Cannot read the USB device number")?
            .trim()
            .parse()?;
        ensure!((1..=127).contains(&number), "Invalid USB device number");
        // Keep the hub port path even if an overcurrent trip removes the device.
        let port = device.join("port");
        let mut guard = Self {
            device: device.to_owned(),
            port: fs::canonicalize(&port).unwrap_or(port),
            number,
            counters: [false; 2],
        };
        guard.counters = guard.read_counters()?;
        guard.check_device()?;
        Ok(guard)
    }

    fn read_counters(&self) -> Result<[bool; 2]> {
        // USB 2 and SuperSpeed can have different logical ports on one connector.
        // Counts are cumulative. A positive count warrants caution even though
        // the event may predate this attachment. Never reset a port or counter.
        let mut available = [false; 2];
        for (i, field) in ["over_current_count", "peer/over_current_count"]
            .iter()
            .enumerate()
        {
            let Some(raw) = optional(&self.port.join(field))? else {
                ensure!(
                    !self.counters[i],
                    "Lost USB overcurrent monitoring. Check the cable and port."
                );
                continue;
            };
            let count: u32 = raw.parse().context("Invalid USB overcurrent counter")?;
            ensure!(
                count == 0,
                "Linux recorded USB overcurrent on this connector (possibly earlier). Disconnect if safe, inspect the cable and use another port."
            );
            available[i] = true;
        }
        Ok(available)
    }

    fn check_device(&self) -> Result<()> {
        if !fs::read_to_string(self.device.join("devnum"))
            .is_ok_and(|n| n.trim().parse() == Ok(self.number))
        {
            return Err(io::Error::from_raw_os_error(libc::ENODEV))
                .context("The USB device disconnected or changed");
        }
        ensure!(
            fs::read_to_string(self.device.join("authorized"))
                .context("Cannot verify USB device authorization")?
                .trim()
                == "1",
            "Linux has not authorized this USB device. Check the connection and USB policy."
        );
        if let Some(role) = optional(&self.port.join("connector/data_role"))? {
            ensure!(
                active_role(&role) == Some("host"),
                "This USB-C port does not report the host data role. Check the cable and ports."
            );
        }
        Ok(())
    }

    pub fn check(&self) -> Result<()> {
        self.read_counters()?;
        self.check_device()
    }

    pub fn monitored(&self) -> bool {
        self.counters[0]
    }

    pub fn description(&self) -> String {
        let events = if self.monitored() {
            "No overcurrent recorded on the USB port."
        } else {
            "USB overcurrent reporting unavailable."
        };
        // A data host may legitimately source OR sink power. Neither role
        // tells us the wattage, actual current or condition of the cable.
        let role = fs::read_to_string(self.port.join("connector/power_role")).unwrap_or_default();
        let power = match active_role(role.trim()) {
            Some("source") => "This computer is set to supply USB-C power.",
            Some("sink") => "This computer is set to receive USB-C power.",
            _ => "USB-C power direction unknown.",
        };
        format!("{events} {power}")
    }
}
