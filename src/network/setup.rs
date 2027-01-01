//! Automatic cable setup runs on the pairing worker, never in the UI or doctor.
use super::{ConnectStatus, Options, Scan, Selection, Transport, scan, select};
use anyhow::{Result, ensure};
use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use super::usb_helper::Helper;

// Some Thunderbolt cables briefly enumerate a USB Mac before the network comes up.
#[cfg(target_os = "linux")]
const USB_SETTLE: Duration = Duration::from_secs(4);
const SETUP_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkStatus {
    Waiting,
    Checking,
    Authorizing,
    Starting,
    Using(Transport, String),
}

impl fmt::Display for LinkStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Waiting => write!(f, "Waiting for USB or Thunderbolt…"),
            Self::Checking => write!(f, "Checking for Thunderbolt…"),
            Self::Authorizing => write!(f, "Approve USB access in Ubuntu…"),
            Self::Starting => write!(f, "Starting the USB connection…"),
            Self::Using(transport, name) => write!(f, "Using {} on {name}", transport.label()),
        }
    }
}

#[derive(Default)]
struct Setup {
    #[cfg(target_os = "linux")]
    candidate: Option<(String, Instant)>,
    #[cfg(target_os = "linux")]
    helper: Option<Helper>,
}

enum Step {
    Wait(LinkStatus),
    #[cfg(target_os = "linux")]
    Start(String),
    Ready(Selection),
}

impl Setup {
    fn step(&mut self, snapshot: &Scan, options: &Options, _now: Instant) -> Result<Step> {
        let selected = select(snapshot, options);
        // Explicit interface and IP constraints must never be silently changed.
        if !options.automatic() {
            return selected.map(Step::Ready);
        }

        #[cfg(target_os = "linux")]
        {
            if selected
                .as_ref()
                .is_ok_and(|s| s.transport == Transport::Thunderbolt)
            {
                return selected.map(Step::Ready);
            }
            if let [mac] = snapshot.usb.as_slice()
                && let Some(reason) = &mac.blocked
            {
                anyhow::bail!("{reason}");
            }
            if let Some(helper) = &mut self.helper {
                helper.check()?;
                ensure!(
                    matches!(snapshot.usb.as_slice(), [mac] if mac.key == helper.key),
                    "The USB connection changed during setup. Choose Connect to try again."
                );
                if let Ok(mut selected) = selected {
                    selected.helper = self.helper.take();
                    return Ok(Step::Ready(selected));
                }
                let state = if snapshot.usb[0].available {
                    LinkStatus::Authorizing
                } else {
                    LinkStatus::Starting
                };
                return Ok(Step::Wait(state));
            }
            if selected.is_err() {
                ensure!(
                    snapshot.usb.len() <= 1,
                    "Connect one Mac at a time for automatic USB setup."
                );
                if let [mac] = snapshot.usb.as_slice() {
                    // Never take over an existing helper or a kernel-owned pair.
                    if !mac.available
                        || snapshot
                            .cables
                            .iter()
                            .any(|c| c.kind != Transport::Thunderbolt)
                    {
                        self.candidate = None;
                        return Ok(Step::Wait(LinkStatus::Starting));
                    }
                    if let Some((key, since)) = &self.candidate
                        && key == &mac.key
                    {
                        if _now.duration_since(*since) >= USB_SETTLE {
                            return Ok(Step::Start(key.clone()));
                        }
                    } else {
                        self.candidate = Some((mac.key.clone(), _now));
                    }
                    return Ok(Step::Wait(LinkStatus::Checking));
                }
                self.candidate = None;
            }
        }

        Ok(match selected {
            Ok(link) => Step::Ready(link),
            Err(_) => Step::Wait(LinkStatus::Waiting),
        })
    }
}

pub(super) fn prepare(
    options: &Options,
    cancel: &AtomicBool,
    mut status: impl FnMut(ConnectStatus),
) -> Result<Selection> {
    let mut setup = Setup::default();
    let started = Instant::now();
    let mut previous = None;
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Pairing canceled");
        let step = setup.step(&scan()?, options, Instant::now())?;
        let state = match step {
            Step::Ready(link) => {
                status(ConnectStatus::Link(LinkStatus::Using(
                    link.transport,
                    link.name.clone(),
                )));
                return Ok(link);
            }
            #[cfg(target_os = "linux")]
            Step::Start(key) => {
                ensure!(!cancel.load(Ordering::Relaxed), "Pairing canceled");
                setup.helper = Some(Helper::start(&key)?);
                LinkStatus::Authorizing
            }
            Step::Wait(state) => state,
        };
        ensure!(
            started.elapsed() < SETUP_TIMEOUT,
            "The cable did not become ready. Check Connection diagnostics and choose Connect to try again."
        );
        if previous.as_ref() != Some(&state) {
            status(ConnectStatus::Link(state.clone()));
            previous = Some(state);
        }
        thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{Address, Cable};

    fn cable(name: &str, kind: Transport, index: u32) -> Cable {
        Cable {
            name: name.into(),
            kind,
            driver: "test".into(),
            #[cfg(target_os = "linux")]
            usb_device: None,
            up: true,
            addresses: vec![Address {
                ip: format!("fe80::{index}").parse().unwrap(),
                prefix: 64,
                index,
            }],
        }
    }

    #[test]
    fn waits_for_a_link_and_chooses_ready_thunderbolt_unless_pinned() {
        let now = Instant::now();
        let mut setup = Setup::default();
        let auto = Options::default();
        let mut snapshot = Scan::default();
        assert!(matches!(
            setup.step(&snapshot, &auto, now).unwrap(),
            Step::Wait(LinkStatus::Waiting)
        ));
        snapshot.cables.push(cable("usb0", Transport::Usb2, 1));
        snapshot
            .cables
            .push(cable("thunderbolt0", Transport::Thunderbolt, 2));
        let chosen = |setup: &mut Setup, scan: &Scan, options: &Options| {
            let Step::Ready(link) = setup.step(scan, options, now).unwrap() else {
                panic!("expected a ready cable");
            };
            link.name
        };
        assert_eq!(chosen(&mut setup, &snapshot, &auto), "thunderbolt0");
        let manual = Options {
            interface: Some("usb0".into()),
            peer: None,
        };
        assert_eq!(chosen(&mut setup, &snapshot, &manual), "usb0");
        snapshot.cables[1].up = false;
        assert_eq!(chosen(&mut setup, &snapshot, &auto), "usb0");
        snapshot.cables[1].up = true;
        snapshot.cables[1].addresses.clear();
        assert_eq!(chosen(&mut setup, &snapshot, &auto), "usb0");
        snapshot.cables[0].up = false;
        assert!(setup.step(&snapshot, &manual, now).is_err());
    }

    #[test]
    fn cancellation_before_setup_does_not_even_scan() {
        let cancel = AtomicBool::new(true);
        assert!(
            prepare(&Options::default(), &cancel, |_| panic!(
                "unexpected status"
            ))
            .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use crate::network::usb_helper::Candidate;
        use std::process::Command;

        fn mac() -> Scan {
            Scan {
                usb: vec![Candidate {
                    key: "3-4:11".into(),
                    available: true,
                    blocked: None,
                }],
                ..Scan::default()
            }
        }

        #[test]
        fn a_port_fault_blocks_authorization_and_does_not_affect_ready_thunderbolt() {
            let mut setup = Setup::default();
            let now = Instant::now();
            let mut snapshot = mac();
            let options = Options::default();
            assert!(matches!(
                setup.step(&snapshot, &options, now).unwrap(),
                Step::Wait(LinkStatus::Checking)
            ));
            snapshot.usb[0].blocked = Some("USB overcurrent".into());
            assert!(setup.step(&snapshot, &options, now + USB_SETTLE).is_err());
            assert!(setup.helper.is_none());
            snapshot
                .cables
                .push(cable("tb0", Transport::Thunderbolt, 7));
            assert!(matches!(
                setup.step(&snapshot, &options, now + USB_SETTLE).unwrap(),
                Step::Ready(link) if link.transport == Transport::Thunderbolt
            ));
        }

        #[test]
        fn transient_usb_during_thunderbolt_negotiation_does_not_start_a_helper() {
            let mut setup = Setup::default();
            let now = Instant::now();
            let mut snapshot = mac();
            let auto = Options::default();
            assert!(matches!(
                setup.step(&snapshot, &auto, now).unwrap(),
                Step::Wait(LinkStatus::Checking)
            ));
            snapshot
                .cables
                .push(cable("thunderbolt0", Transport::Thunderbolt, 7));
            assert!(
                matches!(setup.step(&snapshot, &auto, now + USB_SETTLE).unwrap(), Step::Ready(link) if link.transport == Transport::Thunderbolt && link.helper.is_none())
            );
        }

        #[test]
        fn only_one_stable_unclaimed_mac_can_request_authorization() {
            let mut setup = Setup::default();
            let now = Instant::now();
            let mut snapshot = mac();
            let auto = Options::default();
            let manual = Options {
                interface: Some("thunderbolt0".into()),
                peer: None,
            };
            assert!(setup.step(&snapshot, &manual, now).is_err());
            snapshot.usb.push(Candidate {
                key: "3-1:13".into(),
                available: true,
                blocked: None,
            });
            assert!(setup.step(&snapshot, &auto, now).is_err());
            snapshot.usb.pop();
            snapshot.usb[0].available = false;
            for instant in [now, now + USB_SETTLE] {
                assert!(matches!(
                    setup.step(&snapshot, &auto, instant).unwrap(),
                    Step::Wait(LinkStatus::Starting)
                ));
            }
            snapshot.usb[0].available = true;
            assert!(matches!(
                setup.step(&snapshot, &auto, now + USB_SETTLE).unwrap(),
                Step::Wait(LinkStatus::Checking)
            ));
            snapshot.usb[0].key = "3-4:12".into();
            assert!(matches!(
                setup.step(&snapshot, &auto, now + 2 * USB_SETTLE).unwrap(),
                Step::Wait(LinkStatus::Checking)
            ));
            assert!(
                matches!(setup.step(&snapshot, &auto, now + 3 * USB_SETTLE).unwrap(), Step::Start(key) if key == "3-4:12")
            );
        }

        #[test]
        fn an_existing_usb_adapter_is_reused_without_launching_another_helper() {
            let mut snapshot = mac();
            let mut setup = Setup::default();
            for name in ["udtusb0", "enx-native"] {
                snapshot.cables = vec![cable(name, Transport::Usb2, 3)];
                assert!(
                    matches!(setup.step(&snapshot, &Options::default(), Instant::now()).unwrap(), Step::Ready(link) if link.helper.is_none() && link.name == name)
                );
            }
        }

        #[test]
        fn pending_approval_transfers_control_to_the_ready_session_until_drop() {
            let dir = tempfile::tempdir().unwrap();
            let stopped = dir.path().join("stopped");
            let mut child = Command::new("/bin/sh");
            child.current_dir(dir.path()).args([
                "-c",
                r#"
                test "$0" = "--desktop" && test "$1" = "3-4:11" || exit 9
                cat > /dev/null
                touch stopped
            "#,
            ]);
            let mut setup = Setup {
                helper: Some(Helper::spawn(child, "3-4:11").unwrap()),
                ..Setup::default()
            };
            let mut snapshot = mac();
            let auto = Options::default();
            let now = Instant::now();
            assert!(matches!(
                setup.step(&snapshot, &auto, now).unwrap(),
                Step::Wait(LinkStatus::Authorizing)
            ));
            snapshot.usb[0].available = false;
            assert!(matches!(
                setup.step(&snapshot, &auto, now).unwrap(),
                Step::Wait(LinkStatus::Starting)
            ));
            snapshot.cables.push(cable("udtusb0", Transport::Usb2, 6));
            let Step::Ready(link) = setup.step(&snapshot, &auto, now).unwrap() else {
                panic!("USB was ready");
            };
            drop(setup);
            assert!(link.helper.is_some());
            assert!(!stopped.exists());
            drop(link);
            for _ in 0..100 {
                if stopped.exists() {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("helper remained active after disconnect");
        }

        #[test]
        fn authorization_cannot_continue_on_a_replaced_usb_device() {
            let mut child = Command::new("/bin/sh");
            child.args(["-c", "cat > /dev/null"]);
            let mut setup = Setup {
                helper: Some(Helper::spawn(child, "3-4:10").unwrap()),
                ..Setup::default()
            };
            let mut snapshot = mac();
            snapshot.cables.push(cable("udtusb0", Transport::Usb2, 6));
            assert!(
                setup
                    .step(&snapshot, &Options::default(), Instant::now())
                    .is_err()
            );
        }
    }
}
