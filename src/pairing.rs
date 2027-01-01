//! One private local TLS identity and one pinned peer per user.
//! Identity is independent of cable type, bus number, address and TLS role.
use anyhow::{Context, Result, ensure};
use ring::digest::{SHA256, digest};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use zeroize::Zeroize;

pub(crate) type Fingerprint = [u8; 32];

pub(crate) fn fingerprint(cert: &CertificateDer<'_>) -> Fingerprint {
    digest(&SHA256, cert.as_ref()).as_ref().try_into().unwrap()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    cert: Vec<u8>,
    key: Vec<u8>,
    pub peer: Option<Fingerprint>,
}

impl Drop for Identity {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let credentials = rcgen::generate_simple_self_signed(vec!["usb-transfer.local".into()])?;
        Ok(Self {
            cert: credentials.cert.der().to_vec(),
            key: credentials.signing_key.serialize_der(),
            peer: None,
        })
    }

    pub fn credentials(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        (
            vec![CertificateDer::from(self.cert.clone())],
            PrivatePkcs8KeyDer::from(self.key.clone()).into(),
        )
    }

    pub fn fingerprint(&self) -> Fingerprint {
        fingerprint(&CertificateDer::from(self.cert.as_slice()))
    }
}

#[derive(Clone)]
pub struct PairingStore {
    directory: PathBuf,
}

impl PairingStore {
    pub const APP_ID: &'static str = "usb-direct-transfer";

    pub fn new(app_data: PathBuf) -> Self {
        Self {
            directory: app_data.join("pairing"),
        }
    }

    fn path(&self) -> PathBuf {
        self.directory.join("computer.json")
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    // Also recognize the standard layout in a backup or another user's home.
    // Windows places the app's files under an extra "data" directory.
    pub(crate) fn is_private_directory(path: &Path, active: Option<&Path>) -> bool {
        let named =
            |p: &Path, name: &str| p.file_name().is_some_and(|s| s.eq_ignore_ascii_case(name));
        if !named(path, "pairing") {
            return false;
        }
        Some(path) == active
            || path.parent().is_some_and(|parent| {
                named(parent, Self::APP_ID)
                    || (named(parent, "data")
                        && parent.parent().is_some_and(|p| named(p, Self::APP_ID)))
            })
    }

    #[cfg(unix)]
    fn private_directory(&self, create: bool) -> Result<bool> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        if create {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.directory)?;
        }
        let metadata = match fs::symlink_metadata(&self.directory) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !create => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        // SAFETY: geteuid takes no arguments and does not change process state.
        ensure!(
            metadata.is_dir()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0,
            "The pairing folder must be private to your account."
        );
        Ok(true)
    }

    #[cfg(not(unix))]
    fn private_directory(&self, _: bool) -> Result<bool> {
        anyhow::bail!("Remembering computers is available on Ubuntu and macOS.")
    }

    pub fn remembered(&self) -> Result<bool> {
        Ok(self.load()?.is_some())
    }

    pub fn forget(&self) -> Result<()> {
        if self.private_directory(false)? {
            match fs::remove_file(self.path()) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn load(&self) -> Result<Option<Identity>> {
        if !self.private_directory(false)? {
            return Ok(None);
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match options.open(self.path()) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= 16384,
            "Invalid pairing file."
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid takes no arguments and does not change process state.
            ensure!(
                metadata.uid() == unsafe { libc::geteuid() }
                    && metadata.mode() & 0o077 == 0
                    && metadata.nlink() == 1,
                "The pairing file must be private to your account."
            );
        }
        let identity: Identity = serde_json::from_reader(file).context("Reading saved pairing")?;
        ensure!(
            identity.peer.is_some() && identity.peer != Some(identity.fingerprint()),
            "Invalid saved computer."
        );
        let (cert, key) = identity.credentials();
        rustls::sign::CertifiedKey::from_der(cert, key, &rustls::crypto::ring::default_provider())
            .context("Invalid saved identity")?;
        Ok(Some(identity))
    }

    pub(crate) fn identity(&self) -> Result<Identity> {
        match self.load()? {
            Some(identity) => Ok(identity),
            None => Identity::generate(),
        }
    }

    // First use creates a new file. Replacing a saved peer requires both code confirmations.
    pub(crate) fn remember(&self, mut identity: Identity, peer: Fingerprint) -> Result<()> {
        ensure!(
            peer != identity.fingerprint(),
            "Cannot remember this computer as its own peer."
        );
        self.private_directory(true)?;
        let existing = self.load()?;
        ensure!(
            existing.as_ref().map(|old| (old.fingerprint(), old.peer))
                == identity
                    .peer
                    .map(|peer| (identity.fingerprint(), Some(peer))),
            "Pairing changed while connecting. Try again."
        );
        identity.peer = Some(peer);
        let mut tmp = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(tmp.as_file_mut(), &identity)?;
        tmp.as_file().sync_all()?;
        if existing.is_some() {
            tmp.persist(self.path())?;
        } else {
            tmp.persist_noclobber(self.path())?;
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn private_identity_is_created_only_when_remembered_and_deleted_on_forget() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = PairingStore::new(tmp.path().to_owned());
        let id = store.identity()?;
        let fingerprint = id.fingerprint();
        assert!(!store.path().exists());
        store.remember(id, [7; 32])?;
        assert_eq!(
            fs::metadata(store.path())?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&store.directory)?.permissions().mode() & 0o777,
            0o700
        );
        let saved = store.identity()?;
        assert_eq!(saved.fingerprint(), fingerprint);
        assert_eq!(saved.peer, Some([7; 32]));
        store.forget()?;
        assert!(!store.remembered()?);
        assert_ne!(store.identity()?.fingerprint(), fingerprint);
        assert!(store.remember(saved, [8; 32]).is_err());
        assert!(!store.remembered()?);
        Ok(())
    }

    #[test]
    fn rejects_untrusted_files_instead_of_reusing_or_overwriting_them() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = PairingStore::new(tmp.path().to_owned());
        store.remember(store.identity()?, [4; 32])?;
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644))?;
        assert!(store.remembered().is_err());
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o600))?;
        fs::write(store.path(), b"corrupt")?;
        assert!(store.remembered().is_err());
        store.forget()?;
        let unrelated = tmp.path().join("unrelated");
        fs::write(&unrelated, b"keep this")?;
        symlink(&unrelated, store.path())?;
        assert!(store.remembered().is_err());
        store.forget()?;
        assert_eq!(fs::read(unrelated)?, b"keep this");
        Ok(())
    }
}
