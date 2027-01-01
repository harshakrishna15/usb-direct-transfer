//! A queued selection keeps metadata only. The preview and the send walk use
//! identical rules, so a folder cannot silently acquire new files in the queue.
use super::{
    FileStamp, ItemSize, MAX_DEPTH, MAX_ENTRIES, Modified, is_directory, is_link, is_regular,
    receiver::is_staging,
};
use crate::{PairingStore, SessionError};
use anyhow::{Context, Result, ensure};
use ring::digest;
use std::borrow::Cow;
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FolderPreview {
    size: ItemSize,
    fingerprint: [u8; 32],
}

#[derive(Debug, Clone)]
pub struct SelectedSource {
    path: PathBuf,
    original: Result<(FileStamp, bool), String>,
    folder: Option<Arc<OnceLock<Result<FolderPreview, String>>>>,
}

pub(super) enum Node {
    File(FileStamp),
    Directory(Modified),
    Skipped(&'static str),
}

impl SelectedSource {
    /// Pin the selected file or directory at submission time. Folder contents
    /// are inspected separately on the desktop preview worker.
    pub fn new(path: PathBuf) -> Self {
        // A trailing slash would make symlink_metadata follow a directory link.
        let path = match path.file_name() {
            None => path.canonicalize().unwrap_or(path),
            Some(name)
                if !path
                    .as_os_str()
                    .as_encoded_bytes()
                    .ends_with(name.as_encoded_bytes()) =>
            {
                path.components().collect()
            }
            Some(_) => path,
        };
        let metadata = fs::symlink_metadata(&path);
        let folder = metadata
            .as_ref()
            .is_ok_and(is_directory)
            .then(|| Arc::new(OnceLock::new()));
        Self {
            path,
            original: metadata
                .as_ref()
                .map(|m| (FileStamp::of(m), is_regular(m)))
                .map_err(ToString::to_string),
            folder,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Only reads metadata. A failed preview must not turn into a different
    /// selection just because a new file later appears at the same path.
    pub fn preview(
        &self,
        store: Option<&PairingStore>,
        canceled: impl Fn() -> bool,
    ) -> Result<ItemSize> {
        SourceInspector::new(store)?.preview(self, canceled)
    }

    pub(crate) fn capture_folder(&self, store: Option<&PairingStore>) {
        if self.folder.is_some() {
            // Report errors through the normal preparation event for this batch.
            let _ = self.preview(store, || false);
        }
    }

    pub(super) fn scan(
        &self,
        inspector: &mut SourceInspector,
        limit: usize,
        canceled: impl Fn() -> bool,
        mut visit: impl FnMut(&Path, &[String], Node) -> Result<()>,
    ) -> Result<()> {
        ensure!(limit > 0, "Too many items");
        let path = inspector.resolve(&self.path)?;
        let metadata = self.check_root(&path)?;
        let Some(folder) = &self.folder else {
            let node = if is_regular(&metadata) {
                Node::File(FileStamp::of(&metadata))
            } else if is_link(&metadata) {
                Node::Skipped("link")
            } else {
                Node::Skipped("special file")
            };
            return visit(&path, &[], node);
        };
        let current = inspector.walk(&path, &metadata, limit, &canceled, visit)?;
        let original = folder
            .get_or_init(|| Ok(current))
            .as_ref()
            .map_err(|message| anyhow::anyhow!("{message}"))?;
        ensure!(
            current == *original,
            SessionError::SelectionChanged(self.path.clone())
        );
        Ok(())
    }

    fn check_root(&self, path: &Path) -> Result<Metadata> {
        let (stamp, regular) = self
            .original
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            FileStamp::of(&metadata) == *stamp
                && is_regular(&metadata) == *regular
                && is_directory(&metadata) == self.folder.is_some(),
            SessionError::SelectionChanged(self.path.clone())
        );
        Ok(metadata)
    }
}

impl AsRef<Path> for SelectedSource {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

/// Reuse parent resolution for consecutive items from the same file picker.
/// Create a new inspector for each preview batch and each send.
pub struct SourceInspector {
    active: Option<PathBuf>,
    parent: Option<(PathBuf, PathBuf)>,
}

impl SourceInspector {
    pub fn new(store: Option<&PairingStore>) -> Result<Self> {
        let active = match store.map(|s| s.directory().canonicalize()).transpose() {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            active,
            parent: None,
        })
    }

    pub fn preview(
        &mut self,
        source: &SelectedSource,
        canceled: impl Fn() -> bool,
    ) -> Result<ItemSize> {
        let path = self.resolve(&source.path)?;
        let Some(folder) = &source.folder else {
            let (stamp, regular) = source
                .original
                .as_ref()
                .map_err(|message| anyhow::anyhow!("{message}"))?;
            ensure!(*regular, "Unavailable item");
            return Ok(ItemSize::File(stamp.bytes));
        };
        let preview = folder.get_or_init(|| {
            source
                .check_root(&path)
                .and_then(|metadata| {
                    self.walk(&path, &metadata, MAX_ENTRIES, &canceled, |_, _, _| Ok(()))
                })
                .map_err(|error| format!("{error:#}"))
        });
        preview
            .as_ref()
            .map(|p| p.size)
            .map_err(|message| anyhow::anyhow!("{message}"))
    }

    fn allowed(&self, path: &Path) -> Result<()> {
        ensure!(
            !PairingStore::is_private_directory(path, self.active.as_deref()),
            "Cannot transfer private pairing data"
        );
        ensure!(!is_staging(path), "Cannot transfer staging data");
        Ok(())
    }

    fn resolve<'p>(&mut self, path: &'p Path) -> Result<Cow<'p, Path>> {
        // Resolve ancestor aliases, never a final link. Inspect the resolved
        // parent itself before caching it, even for an explicit single file.
        let parent = path
            .parent()
            .context("Select an item below the filesystem root")?;
        if self
            .parent
            .as_ref()
            .is_none_or(|(cached, _)| cached != parent)
        {
            let resolved = if parent.as_os_str().is_empty() {
                std::env::current_dir()?
            } else {
                parent.canonicalize()?
            };
            for ancestor in resolved.ancestors() {
                self.allowed(ancestor)?;
            }
            self.parent = Some((parent.to_owned(), resolved));
        }
        let (_, resolved) = self.parent.as_ref().expect("cached parent");
        let path = if parent == resolved {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(resolved.join(path.file_name().context("Missing filename")?))
        };
        self.allowed(&path)?;
        Ok(path)
    }

    fn walk(
        &self,
        path: &Path,
        metadata: &Metadata,
        limit: usize,
        canceled: &impl Fn() -> bool,
        visit: impl FnMut(&Path, &[String], Node) -> Result<()>,
    ) -> Result<FolderPreview> {
        let mut walk = Walker {
            active: self.active.as_deref(),
            canceled,
            visit,
            remaining: limit,
            files: 0,
            bytes: 0,
            fingerprint: digest::Context::new(&digest::SHA256),
        };
        walk.entry(&mut path.to_owned(), metadata, &mut Vec::new())?;
        Ok(FolderPreview {
            size: ItemSize::Folder {
                files: walk.files,
                bytes: walk.bytes,
            },
            fingerprint: walk.fingerprint.finish().as_ref().try_into().unwrap(),
        })
    }
}

struct Walker<'a, V> {
    active: Option<&'a Path>,
    canceled: &'a dyn Fn() -> bool,
    visit: V,
    remaining: usize,
    files: usize,
    bytes: u64,
    fingerprint: digest::Context,
}

impl<V: FnMut(&Path, &[String], Node) -> Result<()>> Walker<'_, V> {
    fn entry(
        &mut self,
        path: &mut PathBuf,
        metadata: &Metadata,
        relative: &mut Vec<String>,
    ) -> Result<()> {
        ensure!(!(self.canceled)(), "Transfer preparation canceled");
        ensure!(relative.len() <= MAX_DEPTH, "Folder is nested too deeply");
        self.remaining = self.remaining.checked_sub(1).context("Too many items")?;
        let stamp = FileStamp::of(metadata);
        let node = if is_link(metadata) {
            Node::Skipped("link")
        } else if is_regular(metadata) {
            self.files += 1;
            self.bytes = self
                .bytes
                .checked_add(metadata.len())
                .context("Transfer size overflow")?;
            Node::File(stamp)
        } else if !is_directory(metadata) {
            Node::Skipped("special file")
        } else if PairingStore::is_private_directory(path, self.active) {
            Node::Skipped("private pairing data")
        } else if is_staging(path) {
            Node::Skipped("transfer staging data")
        } else {
            Node::Directory(stamp.modified)
        };
        let descend = matches!(node, Node::Directory(_));
        if let Some(name) = relative.last()
            && !matches!(node, Node::Skipped(_))
        {
            // Entries are visited in sorted preorder. Depth and name length
            // distinguish a nested file from a similarly named sibling.
            let hash = &mut self.fingerprint;
            hash.update(&(relative.len() as u64).to_be_bytes());
            hash.update(&(name.len() as u64).to_be_bytes());
            hash.update(name.as_bytes());
            hash.update(&[u8::from(descend)]);
            hash.update(&stamp.bytes.to_be_bytes());
            hash.update(&stamp.modified.seconds.to_be_bytes());
            hash.update(&stamp.modified.nanoseconds.to_be_bytes());
            #[cfg(unix)]
            {
                hash.update(&stamp.identity.device.to_be_bytes());
                hash.update(&stamp.identity.inode.to_be_bytes());
                hash.update(&stamp.identity.changed.to_be_bytes());
                hash.update(&stamp.identity.changed_nanos.to_be_bytes());
            }
            #[cfg(not(unix))]
            hash.update(&serde_json::to_vec(&stamp.identity)?);
        }
        (self.visit)(path, relative, node)?;
        if !descend {
            return Ok(());
        }
        let mut children = Vec::new();
        for child in fs::read_dir(path.as_path())? {
            ensure!(children.len() < self.remaining, "Too many items");
            ensure!(!(self.canceled)(), "Transfer preparation canceled");
            let child = child?;
            children.push((child.file_name(), child));
        }
        children.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        for (name, child) in children {
            path.push(&name);
            match name.into_string() {
                Ok(name) => {
                    relative.push(name);
                    self.entry(path, &child.metadata()?, relative)?;
                }
                Err(name) => {
                    self.remaining = self.remaining.checked_sub(1).context("Too many items")?;
                    relative.push(name.to_string_lossy().into_owned());
                    (self.visit)(path, relative, Node::Skipped("filename is not UTF-8"))?;
                }
            }
            relative.pop();
            path.pop();
        }
        Ok(())
    }
}
