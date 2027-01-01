//! Fixed-width reads shared by the session and file transfer protocols.
use std::io::{self, Read, Write};

pub(crate) trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send + ?Sized> ReadWrite for T {}

pub(crate) fn read_array<const N: usize>(stream: &mut (impl Read + ?Sized)) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The session always expects more framed data until it explicitly closes.
/// Classify EOF and socket timeouts here, where we know the I/O is from the
/// peer. The very same errors on a local file must remain file errors.
pub(crate) struct PeerStream<T>(pub T);

fn peer_error(error: io::Error) -> io::Error {
    use io::ErrorKind::*;
    match error.kind() {
        UnexpectedEof | TimedOut | WouldBlock | WriteZero => {
            io::Error::new(ConnectionAborted, error)
        }
        _ => error,
    }
}

impl<T: Read> Read for PeerStream<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buffer).map_err(peer_error)? {
            0 if !buffer.is_empty() => Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "The other computer closed the connection",
            )),
            count => Ok(count),
        }
    }
}

impl<T: Write> Write for PeerStream<T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let count = self.0.write(buffer).map_err(peer_error)?;
        if count == 0 && !buffer.is_empty() {
            return Err(peer_error(io::ErrorKind::WriteZero.into()));
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().map_err(peer_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionError;

    #[test]
    fn only_peer_eof_and_timeouts_are_disconnects() {
        let mut peer = PeerStream(io::Cursor::new([1, 2]));
        let mut local = io::Cursor::new([1, 2]);
        let classify = |err: io::Error| {
            SessionError::from(anyhow::Error::new(err).context("Receiving files failed"))
        };
        assert!(matches!(
            classify(read_array::<4>(&mut peer).unwrap_err()),
            SessionError::ConnectionLost(_)
        ));
        assert!(matches!(
            classify(read_array::<4>(&mut local).unwrap_err()),
            SessionError::Other(_)
        ));
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut] {
            assert!(matches!(
                classify(peer_error(kind.into())),
                SessionError::ConnectionLost(_)
            ));
            assert!(matches!(classify(kind.into()), SessionError::Other(_)));
        }
    }
}
