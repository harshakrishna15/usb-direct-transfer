//! Validate names from the wire, escape display labels and select local filenames.
use anyhow::{Result, ensure};
use std::path::{Component, Path};

const MAX_WIRE_NAME_BYTES: usize = 1024;
const MAX_LOCAL_NAME: usize = 255;

pub(super) fn wire_path(root: &str, relative: &[String]) -> String {
    display_name(&raw_wire_path(root, relative))
}

/// Escape control and directional formatting characters in a displayed path.
/// Always retain the original path separately for filesystem access.
pub fn display_path(path: &Path) -> String {
    display_name(&path.to_string_lossy())
}

pub(crate) fn display_name(value: &str) -> String {
    use std::fmt::Write as _;
    let mut result = String::new();
    for ch in value.chars() {
        if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            let _ = write!(result, "{}", ch.escape_default());
        } else {
            result.push(ch);
        }
    }
    result
}

pub(super) fn raw_wire_path(root: &str, relative: &[String]) -> String {
    std::iter::once(root)
        .chain(relative.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("/")
}

pub(super) fn validate_component(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= MAX_WIRE_NAME_BYTES
            && name != "."
            && name != ".."
            && !name.contains(['/', '\0']),
        "Invalid path component"
    );
    Ok(())
}

pub(super) fn validate_local_component(name: &str) -> Result<()> {
    validate_component(name)?;
    let mut components = Path::new(name).components();
    ensure!(
        matches!(components.next(), Some(Component::Normal(_)))
            && components.next().is_none()
            && compatible_name(name) == name,
        "Invalid local filename"
    );
    Ok(())
}

pub(super) fn compatible_name(name: &str) -> String {
    #[cfg(windows)]
    {
        let name: String = name
            .chars()
            .map(|ch| {
                if ch.is_control() || "<>:\"/\\|?*".contains(ch) {
                    '_'
                } else {
                    ch
                }
            })
            .collect();
        let name = name.trim_matches(' ').trim_end_matches(['.', ' ']);
        let Some(stem) = name.split('.').next() else {
            return "_".into();
        };
        let upper = stem.trim_end_matches(' ').to_ascii_uppercase();
        let numbered_device = upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|number| {
                ["1", "2", "3", "4", "5", "6", "7", "8", "9", "¹", "²", "³"].contains(&number)
            });
        if numbered_device
            || ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&upper.as_str())
        {
            return format!("_{name}");
        }
        if name.is_empty() {
            return "_".into();
        }
        name.to_string()
    }
    #[cfg(not(windows))]
    name.to_string()
}

pub(super) fn numbered_name(name: &str, folder: bool, copy: usize) -> String {
    let (stem, extension) = if folder {
        (name, "")
    } else {
        match name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
                (stem, &name[name.len() - extension.len() - 1..])
            }
            _ => (name, ""),
        }
    };
    let suffix = if copy == 1 {
        String::new()
    } else {
        format!(" ({copy})")
    };
    if measured_name_length(name) + suffix.len() <= MAX_LOCAL_NAME {
        return format!("{stem}{suffix}{extension}");
    }
    let extension = truncate_component(extension, MAX_LOCAL_NAME - suffix.len() - 1);
    let available = MAX_LOCAL_NAME - suffix.len() - measured_name_length(extension);
    let stem = truncate_component(stem, available);
    let shortened = format!("{stem}{suffix}{extension}");
    #[cfg(windows)]
    return compatible_name(&shortened);
    #[cfg(not(windows))]
    shortened
}

fn measured_name_length(name: &str) -> usize {
    if cfg!(windows) {
        name.encode_utf16().count()
    } else {
        name.len()
    }
}

fn truncate_component(name: &str, max: usize) -> &str {
    let mut end = name.len();
    while measured_name_length(&name[..end]) > max {
        end -= name[..end]
            .chars()
            .next_back()
            .expect("nonempty name")
            .len_utf8();
    }
    &name[..end]
}
