//! Track the exact files that passed checksum verification through publication.
use super::{
    Entry, FileStamp, Kind, Manifest, copy_exact, display_path, is_directory, is_regular,
    metadata_if_present, resume, sync_directory,
};
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use sync_pool::SyncPool;
use tempfile::NamedTempFile;

mod sync_pool;

pub(super) const MAX_SMALL_FILE: u64 = 64 * 1024;
// Amortize directory syncs while bounding open handles.
const GROUP_SIZE: usize = 64;

// The checksum covers the incoming bytes. Check the file between writes too,
// including the wait for the peer's final digest. Otherwise the next append
// can hide an edit made to an earlier block while the transfer was idle.
pub(super) struct PartWriter<'a> {
    file: &'a File,
    stamp: FileStamp,
}

impl<'a> PartWriter<'a> {
    pub(super) fn new(file: &'a File) -> io::Result<Self> {
        Ok(Self {
            file,
            stamp: FileStamp::of(&file.metadata()?),
        })
    }

    pub(super) fn check(&self) -> io::Result<()> {
        if FileStamp::of(&self.file.metadata()?) != self.stamp {
            return Err(io::Error::other("Partial file changed during transfer"));
        }
        Ok(())
    }
}

impl Write for PartWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.check()?;
        let count = self.file.write(data)?;
        let stamp = FileStamp::of(&self.file.metadata()?);
        if stamp.bytes != self.stamp.bytes + count as u64 {
            return Err(io::Error::other("Unexpected partial file length"));
        }
        self.stamp = stamp;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct PendingFile {
    index: usize,
    file: File,
    target: PathBuf,
}

struct Slot<'a> {
    entry: &'a Entry,
    stamp: Option<FileStamp>,
    time_failed: bool,
}

pub(super) struct Batch<'a> {
    pub(super) stage: &'a Path,
    slots: Vec<Slot<'a>>,
    root_offsets: Vec<usize>,
    pending: Vec<PendingFile>,
    sync_pool: SyncPool,
}

impl<'a> Batch<'a> {
    pub(super) fn new(stage: &'a Path, manifest: &'a Manifest) -> Self {
        let mut slots = Vec::with_capacity(manifest.roots.len());
        let mut root_offsets = Vec::with_capacity(manifest.roots.len());
        for root in &manifest.roots {
            root_offsets.push(slots.len());
            slots.extend(root.entries.iter().map(|entry| Slot {
                entry,
                stamp: None,
                time_failed: false,
            }));
        }
        Self {
            stage,
            slots,
            root_offsets,
            pending: Vec::new(),
            sync_pool: SyncPool::default(),
        }
    }

    pub(super) fn root_offset(&self, root: usize) -> usize {
        self.root_offsets[root]
    }

    // Set the source timestamp through the verified handle, before sampling
    // ctime. A receipt retry must leave already published files untouched.
    pub(super) fn record(&mut self, index: usize, file: &File, staged: bool) -> Result<()> {
        let slot = &mut self.slots[index];
        let Kind::File { bytes, .. } = slot.entry.kind else {
            anyhow::bail!("Expected file in the transfer manifest");
        };
        let mut metadata = file.metadata()?;
        ensure!(
            is_regular(&metadata) && metadata.len() == bytes,
            "Received file changed size"
        );
        #[cfg(unix)]
        if staged {
            use std::os::unix::fs::MetadataExt;
            ensure!(metadata.nlink() == 1, "Staged file has another link");
        }
        if staged && super::Modified::from(&metadata) != slot.entry.modified {
            slot.time_failed = slot.entry.modified.apply_file(file).is_err();
            metadata = file.metadata()?;
        }
        slot.stamp = Some(FileStamp::of(&metadata));
        Ok(())
    }

    pub(super) fn record_directory(
        &mut self,
        index: usize,
        path: &Path,
        staged: bool,
    ) -> Result<bool> {
        let slot = &mut self.slots[index];
        super::require_directory(path)?;
        slot.time_failed = staged && slot.entry.modified.apply(path).is_err();
        let metadata = fs::symlink_metadata(path)?;
        ensure!(is_directory(&metadata), "Received folder changed");
        slot.stamp = Some(FileStamp::of(&metadata));
        Ok(slot.time_failed)
    }

    // The final path must still resolve to the file we checked. The same
    // check covers a completed file recovered from a previous attempt.
    pub(super) fn verify(&self, index: usize, path: &Path) -> Result<bool> {
        self.checked_stamp(index, path, false)?;
        Ok(self.slots[index].time_failed)
    }

    // Only the root being renamed can change ctime. Capture its new stamp
    // immediately so the rest of the batch and the final check stay strict.
    pub(super) fn record_rename(&mut self, index: usize, path: &Path) -> Result<()> {
        let moved = self.checked_stamp(index, path, true)?;
        self.slots[index].stamp = Some(moved);
        Ok(())
    }

    fn checked_stamp(&self, index: usize, path: &Path, renamed: bool) -> Result<FileStamp> {
        let slot = &self.slots[index];
        let stamp = slot.stamp.context("Missing verified entry")?;
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("Verified file is missing: {}", display_path(path)))?;
        let now = FileStamp::of(&metadata);
        let same_kind = match slot.entry.kind {
            Kind::Directory => is_directory(&metadata),
            Kind::File { .. } => is_regular(&metadata),
        };
        ensure!(
            same_kind
                && if renamed {
                    now.after_rename(stamp)
                } else {
                    now == stamp
                },
            "File changed after verification: {}",
            display_path(path)
        );
        Ok(now)
    }

    pub(super) fn add(&mut self, index: usize, target: PathBuf, temp: NamedTempFile) -> Result<()> {
        // Give completed data a stable name so it can be checked and reused
        // even if the process stops before this group is flushed.
        let part = resume::path(self.stage, index);
        let file = temp.persist(&part).map_err(|error| error.error)?;
        self.record(index, &file, true)?;
        self.pending.push(PendingFile {
            index,
            file,
            target,
        });
        if self.pending.len() == GROUP_SIZE {
            self.flush()?;
        }
        Ok(())
    }

    fn move_part(&mut self, index: usize, file: &File, target: &Path) -> Result<()> {
        let part = resume::path(self.stage, index);
        let slot = &mut self.slots[index];
        let stamp = slot.stamp.context("Missing verified partial file")?;
        ensure!(
            stamp == FileStamp::of(&file.metadata()?),
            "Partial file changed before it was saved"
        );
        fs::rename(part, target)?;
        let moved = FileStamp::of(&file.metadata()?);
        ensure!(
            moved.after_rename(stamp),
            "Partial file changed while it was saved"
        );
        slot.stamp = Some(moved);
        Ok(())
    }

    pub(super) fn finish_part(&mut self, index: usize, file: &File, target: &Path) -> Result<()> {
        self.record(index, file, true)?;
        file.sync_all()?;
        self.move_part(index, file, target)?;
        sync_directory(target.parent().context("Missing staging parent")?)
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        // An unsuccessful group must not be resubmitted by the final flush.
        let files = std::mem::take(&mut self.pending);
        if files.is_empty() {
            return Ok(());
        }
        let files = self.sync_pool.sync(files)?;

        let mut parents = HashSet::new();
        let moved = (|| -> Result<()> {
            for PendingFile {
                index,
                file,
                target,
            } in files
            {
                let parent = target.parent().context("Missing staging parent")?;
                self.move_part(index, &file, &target)?;
                parents.insert(parent.to_path_buf());
            }
            Ok(())
        })();
        let synced = (|| -> Result<()> {
            let sync_stage = !parents.is_empty() && !parents.contains(self.stage);
            for parent in parents {
                sync_directory(&parent)?;
            }
            if sync_stage {
                sync_directory(self.stage)?;
            }
            Ok(())
        })();
        moved.and(synced)
    }

    pub(super) fn recover(
        &mut self,
        index: usize,
        target: &Path,
        bytes: u64,
        sha256: &str,
        buffer: &mut [u8],
        mut tick: impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        let part = resume::path(self.stage, index);
        let Some(metadata) = metadata_if_present(&part)? else {
            return Ok(false);
        };
        if !is_regular(&metadata) || metadata.len() != bytes {
            return Ok(false);
        }
        let mut file = resume::open(&part)?;
        let original = file.metadata()?;
        if original.len() != bytes
            || copy_exact(&mut file, &mut io::sink(), bytes, buffer, |_| tick())? != sha256
            || FileStamp::of(&file.metadata()?) != FileStamp::of(&original)
        {
            return Ok(false);
        }
        self.finish_part(index, &file, target)?;
        Ok(true)
    }
}
