use crate::transfer::display_path;
use std::{fmt, io, path::PathBuf};

/// Session events preserve the cause that determines how the user can recover.
/// The command line and diagnostics also need the original error detail.
#[derive(Debug)]
pub enum SessionError {
    ConnectionLost(String),
    NoInterface,
    Declined,
    SenderPreparationFailed,
    Unreadable { path: PathBuf, cause: String },
    SelectionChanged(PathBuf),
    Other(String),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectionLost(detail) | Self::Other(detail) => f.write_str(detail),
            Self::NoInterface => f.write_str(
                "No ready direct USB or Thunderbolt interface. Connect the cable and run doctor.",
            ),
            Self::Declined => f.write_str("The peer declined the batch."),
            Self::SenderPreparationFailed => f.write_str("The sender could not prepare the batch."),
            Self::Unreadable { path, cause } => {
                write!(f, "Cannot read {}: {cause}", display_path(path))
            }
            Self::SelectionChanged(path) => write!(
                f,
                "{} changed after selection. Remove it and add it again to send the current version.",
                display_path(path)
            ),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<anyhow::Error> for SessionError {
    fn from(error: anyhow::Error) -> Self {
        let error = match error.downcast::<Self>() {
            Ok(known) => return known,
            Err(error) => error,
        };
        use io::ErrorKind::*;
        let lost = error.downcast_ref::<io::Error>().is_some_and(|cause| {
            matches!(
                cause.kind(),
                BrokenPipe
                    | ConnectionAborted
                    | ConnectionReset
                    | NotConnected
                    | NetworkUnreachable
                    | NetworkDown
                    | HostUnreachable
            )
        });
        if lost {
            Self::ConnectionLost(format!("{error:#}"))
        } else {
            Self::Other(format!("{error:#}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_errors_keep_diagnostics_through_nested_contexts() {
        use io::ErrorKind::*;
        for kind in [
            BrokenPipe,
            ConnectionReset,
            ConnectionAborted,
            NotConnected,
            NetworkUnreachable,
            NetworkDown,
            HostUnreachable,
        ] {
            let error = anyhow::Error::new(io::Error::new(kind, "connexion interrompue"))
                .context("Writing data")
                .context("Sending files failed");
            let detail = format!("{error:#}");
            assert!(matches!(SessionError::from(error),
                SessionError::ConnectionLost(message) if message == detail));
        }
    }

    #[test]
    fn message_text_does_not_hide_other_failures() {
        let detail = "Broken pipe (os error 32)";
        for error in [
            anyhow::anyhow!(detail),
            io::Error::new(io::ErrorKind::InvalidData, detail).into(),
        ] {
            assert!(matches!(SessionError::from(error),
                SessionError::Other(message) if message == detail));
        }
    }
}
