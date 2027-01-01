//! A per-session display label, exchanged only after both sides authorize.
use crate::stream::{ReadWrite, read_array};
use std::io;

fn usable(name: &str) -> Option<&str> {
    let name = name.trim();
    // A remote label must fit on one line and cannot reorder the status text.
    let invalid = name
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'));
    (!name.is_empty() && !invalid).then_some(name)
}

pub(super) fn local() -> String {
    // Prefer the display name shown in system settings. On systems without
    // one (including Ubuntu with no pretty hostname), use the kernel name.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        #[cfg(target_os = "linux")]
        let (program, args) = ("/usr/bin/hostnamectl", &["--pretty"]);
        #[cfg(target_os = "macos")]
        let (program, args) = ("/usr/sbin/scutil", &["--get", "ComputerName"]);
        if let Ok(output) = std::process::Command::new(program).args(args).output()
            && output.status.success()
            && let Ok(value) = str::from_utf8(&output.stdout)
            && let Some(name) = usable(value)
        {
            return name.to_owned();
        }
    }
    let host = gethostname::gethostname();
    host.to_str()
        .and_then(usable)
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn exchange(stream: &mut dyn ReadWrite, local: &str) -> io::Result<Option<String>> {
    // One byte of length bounds both reads and writes. Zero means unavailable.
    let local = &local[..local.floor_char_boundary(u8::MAX as usize)];
    stream.write_all(&[local.len() as u8])?;
    stream.write_all(local.as_bytes())?;
    stream.flush()?;

    let [length] = read_array(stream)?;
    let mut bytes = [0; u8::MAX as usize];
    let remote = &mut bytes[..length as usize];
    stream.read_exact(remote)?;
    Ok(str::from_utf8(remote)
        .ok()
        .and_then(usable)
        .map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn invalid_or_empty_peer_labels_are_optional() {
        for name in ["", "  ", "bad\nname", "a\u{202e}b", "a\u{2028}b", "ab\0cd"] {
            let mut data = vec![0, name.len() as u8];
            data.extend_from_slice(name.as_bytes());
            assert_eq!(exchange(&mut Cursor::new(data), "").unwrap(), None);
        }
        assert_eq!(exchange(&mut Cursor::new([0, 1, 0xff]), "").unwrap(), None);
        assert!(exchange(&mut Cursor::new([0, 2, b'a']), "").is_err());
    }

    #[test]
    fn local_names_are_bounded_at_a_utf8_boundary() {
        let local = "é".repeat(130);
        let mut data = vec![0; 255];
        data.extend_from_slice(b"\x04 Mac");
        let mut io = Cursor::new(data);
        assert_eq!(exchange(&mut io, &local).unwrap().as_deref(), Some("Mac"));
        assert_eq!(io.get_ref()[0], 254);
        assert_eq!(&io.get_ref()[1..255], &local.as_bytes()[..254]);
    }
}
