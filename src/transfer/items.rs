//! Metadata for the desktop's selection, approval and transfer rows.
use super::{
    Destination, Kind, MAX_DEPTH, MAX_ENTRIES, Manifest, Prepared, Root, display_name,
    display_path, is_directory, is_regular, receiver::is_staging,
};
use anyhow::{Result, ensure};
use std::{fs, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemSize {
    File(u64),
    Folder { files: usize, bytes: u64 },
}

impl ItemSize {
    pub fn bytes(self) -> u64 {
        match self {
            Self::File(bytes) | Self::Folder { bytes, .. } => bytes,
        }
    }

    /// Metadata only. Never open file contents, follow links or descend into
    /// our transfer staging data. Fail a preview rather than show a partial sum.
    pub fn read(path: &Path, canceled: impl Fn() -> bool) -> Result<Self> {
        let normalized = path.components().collect::<std::path::PathBuf>();
        let metadata = fs::symlink_metadata(&normalized)?;
        if is_regular(&metadata) {
            return Ok(Self::File(metadata.len()));
        }
        ensure!(
            is_directory(&metadata) && !is_staging(&normalized),
            "Unavailable item"
        );
        let mut pending = vec![(normalized, 0)];
        let (mut entries, mut files, mut bytes) = (1, 0, 0u64);
        while let Some((directory, depth)) = pending.pop() {
            ensure!(!canceled(), "Preview canceled");
            for entry in fs::read_dir(directory)? {
                ensure!(!canceled(), "Preview canceled");
                entries += 1;
                ensure!(
                    entries <= MAX_ENTRIES && depth < MAX_DEPTH,
                    "Folder exceeds transfer limits"
                );
                let entry = entry?;
                if entry.file_name().to_str().is_none() {
                    continue;
                }
                let metadata = entry.metadata()?;
                if is_regular(&metadata) {
                    files += 1;
                    bytes = bytes
                        .checked_add(metadata.len())
                        .ok_or_else(|| anyhow::anyhow!("Size overflow"))?;
                } else if is_directory(&metadata) && !is_staging(&entry.path()) {
                    pending.push((entry.path(), depth + 1));
                }
            }
        }
        Ok(Self::Folder { files, bytes })
    }
}

/// Only the name and the validated manifest determine what is saved. A peer's
/// parent folder label is for display and is never interpreted as a local path.
#[derive(Debug)]
pub struct TransferItem {
    pub name: String,
    pub parent: Option<String>,
    pub size: Option<ItemSize>,
}

impl Root {
    pub(super) fn item(&self, parent: Option<String>) -> TransferItem {
        let size = match self.entries[0].kind {
            Kind::File { bytes, .. } => ItemSize::File(bytes),
            Kind::Directory => {
                let mut files = 0;
                let mut bytes = 0;
                for entry in &self.entries {
                    if let Kind::File { bytes: count, .. } = entry.kind {
                        files += 1;
                        bytes += count;
                    }
                }
                ItemSize::Folder { files, bytes }
            }
        };
        TransferItem {
            name: display_name(&self.name),
            parent,
            size: Some(size),
        }
    }
}

impl Manifest {
    /// Called after validation, which checks the item count and total byte sum.
    pub(crate) fn items(&self) -> Vec<TransferItem> {
        self.roots
            .iter()
            .enumerate()
            .map(|(i, root)| {
                root.item(
                    self.source_folders
                        .get(i)
                        .map(|folder| display_name(folder)),
                )
            })
            .collect()
    }
}

impl Prepared {
    pub(crate) fn items(&self) -> Vec<TransferItem> {
        self.manifest
            .roots
            .iter()
            .zip(&self.parents)
            .map(|(root, parent)| root.item(Some(display_path(parent))))
            .collect()
    }

    pub(crate) fn offer_locations(&mut self) {
        let home = std::env::home_dir();
        self.manifest.source_folders = self
            .parents
            .iter()
            .map(|path| {
                let label = folder_label(path, home.as_deref());
                (label.len() <= super::MAX_FOLDER_LABEL).then_some(label)
            })
            .collect::<Option<_>>()
            .unwrap_or_default();
    }
}

impl Destination {
    pub(crate) fn folder_label(&self) -> String {
        folder_label(&self.directory, std::env::home_dir().as_deref())
    }
}

// Don't send the local account name for files under the user's home directory.
fn folder_label(path: &Path, home: Option<&Path>) -> String {
    if let Some(relative) = home.and_then(|home| path.strip_prefix(home).ok()) {
        if relative.as_os_str().is_empty() {
            return "~".into();
        }
        return Path::new("~").join(relative).to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::{
        MAX_FOLDER_LABEL, STAGING_DIRECTORY, STAGING_MARKER, describe, scan_batch,
    };
    use std::sync::atomic::AtomicBool;

    #[test]
    fn previews_include_nested_and_hidden_files_but_skip_links_and_staging() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("Trip");
        fs::create_dir_all(folder.join("Videos/Empty"))?;
        fs::write(folder.join("Videos/drone.mp4"), [1; 180])?;
        fs::write(folder.join(".hidden"), [2; 20])?;
        let stage = folder.join(STAGING_DIRECTORY);
        fs::create_dir(&stage)?;
        fs::write(stage.join("format"), STAGING_MARKER)?;
        fs::write(stage.join("part"), [3; 2048])?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&folder, folder.join("cycle"))?;
            std::os::unix::fs::symlink(folder.join(".hidden"), folder.join("link"))?;
            assert!(ItemSize::read(&folder.join("cycle/"), || false).is_err());
        }
        assert_eq!(
            ItemSize::read(&folder.join("Videos/Empty"), || false)?,
            ItemSize::Folder { files: 0, bytes: 0 }
        );
        assert_eq!(
            ItemSize::read(&folder.join(".hidden"), || false)?,
            ItemSize::File(20)
        );
        assert!(ItemSize::read(&folder, || true).is_err());
        let preview = ItemSize::read(&folder, || false)?;
        assert_eq!(
            preview,
            ItemSize::Folder {
                files: 2,
                bytes: 200
            }
        );
        let prepared = scan_batch(&[folder], &AtomicBool::new(false), |_, _| {})?;
        assert_eq!(prepared.items()[0].size, Some(preview));
        let mut progress = prepared.manifest.progress_files();
        let file = progress((4, 70)).unwrap();
        assert_eq!(file.path, "Trip/Videos/drone.mp4");
        assert_eq!(
            (file.number, file.count, file.done, file.total),
            (2, 2, 70, 180)
        );
        Ok(())
    }

    #[test]
    fn folder_labels_are_optional_display_only_and_do_not_change_resume_identity() -> Result<()> {
        let home = Path::new("/home/demo");
        assert_eq!(folder_label(home, Some(home)), "~");
        assert_eq!(
            folder_label(&home.join("Pictures"), Some(home)),
            "~/Pictures"
        );
        assert_eq!(
            folder_label(Path::new("/home/demo2"), Some(home)),
            "/home/demo2"
        );

        let root = tempfile::tempdir()?;
        let file = root.path().join("item");
        fs::write(&file, "data")?;
        let mut batch = super::super::prepare(&[file], &AtomicBool::new(false))?;
        let original = batch.manifest.id()?;
        let old_offer = serde_json::to_value(&batch.manifest)?;
        assert!(old_offer.get("source_folders").is_none());
        let old: Manifest = serde_json::from_value(old_offer)?;
        assert!(old.items()[0].parent.is_none());
        batch.offer_locations();
        assert_eq!(batch.manifest.id()?, original);
        assert_eq!(describe(&batch.manifest)?, 4);
        batch.manifest.source_folders = vec!["~/Docs\nnew".into()];
        assert_eq!(
            batch.manifest.items()[0].parent.as_deref(),
            Some(r"~/Docs\nnew")
        );
        batch.manifest.source_folders.push("extra".into());
        assert!(describe(&batch.manifest).is_err());
        batch.manifest.source_folders = vec!["x".repeat(MAX_FOLDER_LABEL + 1)];
        assert!(describe(&batch.manifest).is_err());
        batch.parents = vec!["x".repeat(MAX_FOLDER_LABEL + 1).into()];
        batch.offer_locations();
        assert!(batch.manifest.source_folders.is_empty());
        Ok(())
    }
}
