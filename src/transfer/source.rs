//! Scan the selection, retain source identities and prepare streaming or prehashed offers.
use super::{
    CHUNK, Checkpoints, Entry, FileStamp, Kind, MAX_DEPTH, MAX_ENTRIES, Manifest, Modified,
    OfferPreview, Prepared, Root, copy_hashed, describe, display_name, display_path, hex_digest,
    is_link, is_regular, names::raw_wire_path, open_regular, receiver::is_staging, resume,
    validate_component,
};
use anyhow::{Context, Result, ensure};
use ring::digest;
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Source {
    pub(super) path: PathBuf,
    stamp: FileStamp,
    pub(super) checkpoint_states: Vec<digest::Context>,
}

impl Source {
    // Check the handle we actually read, then recheck the path after reading.
    // A rename can leave an open handle pointing at the original file.
    pub(super) fn open(&self) -> Result<File> {
        let file = open_regular(&self.path)?;
        self.verify(&file.metadata()?)?;
        Ok(file)
    }

    pub(super) fn verify_path(&self) -> Result<()> {
        self.verify(&fs::symlink_metadata(&self.path)?)
    }

    fn verify(&self, metadata: &Metadata) -> Result<()> {
        ensure!(
            is_regular(metadata) && FileStamp::of(metadata) == self.stamp,
            "File changed while preparing or sending {}",
            display_path(&self.path)
        );
        Ok(())
    }
}

#[derive(Default)]
struct SourceScan {
    files: Vec<Option<Source>>,
    skipped: Vec<String>,
    file_count: usize,
    bytes: u64,
}

impl Prepared {
    pub(crate) fn preview(&self) -> OfferPreview {
        OfferPreview {
            names: self
                .manifest
                .roots
                .iter()
                .map(|root| root.name.clone())
                .collect(),
            bytes: self.bytes,
        }
    }

    pub(crate) fn enable_streaming(&mut self, paths: &[PathBuf]) -> Result<()> {
        // Scope saved data to the same selection, even when another folder
        // contains items with identical names, sizes and modification times.
        let mut hash = digest::Context::new(&digest::SHA256);
        hash.update(b"usb-direct-transfer streaming source");
        hash.update(&(paths.len() as u64).to_be_bytes());
        for path in paths {
            let path = std::path::absolute(path)?;
            let bytes = path.as_os_str().as_encoded_bytes();
            hash.update(&(bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        for source in self.sources.iter().flatten() {
            hash.update(&serde_json::to_vec(&source.stamp.identity)?);
        }
        self.manifest.stream_id = Some(hex_digest(hash.finish()));
        describe(&self.manifest)?;
        Ok(())
    }

    pub(crate) fn omit_checkpoints(&mut self) -> bool {
        if self.manifest.checkpoints.is_empty() {
            return false;
        }
        self.manifest.checkpoints.clear();
        for source in self.sources.iter_mut().flatten() {
            source.checkpoint_states = Vec::new();
        }
        true
    }
}

#[cfg(test)]
pub fn prepare(paths: &[PathBuf], cancelled: &AtomicBool) -> Result<Prepared> {
    prepare_with_preview(paths, cancelled, |_| Ok(()))
}

#[cfg(test)]
pub(crate) fn prepare_with_preview(
    paths: &[PathBuf],
    cancelled: &AtomicBool,
    preview: impl FnOnce(OfferPreview) -> Result<()>,
) -> Result<Prepared> {
    let mut batch = scan_batch(paths, cancelled, |_, _| {})?;
    preview(batch.preview())?;
    batch.finish_hashes(cancelled, |_, _| {})?;
    Ok(batch)
}

pub(crate) fn scan_batch(
    paths: &[PathBuf],
    cancelled: &AtomicBool,
    mut scanned: impl FnMut(usize, u64),
) -> Result<Prepared> {
    let mut manifest = Manifest {
        roots: Vec::new(),
        skipped: Vec::new(),
        checkpoints: BTreeMap::new(),
        stream_id: None,
        deflate_1m: false,
        reuse_1m: false,
        source_folders: Vec::new(),
    };
    let mut parents = Vec::new();
    let mut sources = SourceScan::default();
    scanned(0, 0);
    for path in paths {
        ensure!(
            !cancelled.load(Ordering::Relaxed),
            "Transfer preparation canceled"
        );
        // stat follows a final directory symlink spelled with a trailing slash.
        let normalized: PathBuf = path.components().collect();
        let canonical;
        let path = if normalized.file_name().is_some() {
            normalized.as_path()
        } else {
            canonical = path.canonicalize()?;
            &canonical
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .with_context(|| {
                format!(
                    "Select a named item with a UTF-8 filename: {}",
                    display_path(path)
                )
            })?;
        let mut root = Root {
            name: name.into(),
            entries: Vec::new(),
        };
        validate_component(name)?;
        scan(
            path,
            Vec::new(),
            &mut root,
            &mut sources,
            cancelled,
            &mut scanned,
        )
        .map_err(|error| crate::SessionError::Unreadable {
            path: path.to_owned(),
            cause: format!("{error:#}"),
        })?;
        if !root.entries.is_empty() {
            parents.push(path.parent().unwrap_or(Path::new("")).to_owned());
            manifest.roots.push(root);
        }
    }
    manifest.skipped = sources.skipped;
    ensure!(
        !manifest.roots.is_empty(),
        "No transferable files or folders. Skipped: {}",
        manifest
            .skipped
            .iter()
            .map(|line| display_name(line))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(Prepared {
        manifest,
        bytes: sources.bytes,
        usb3_speed: None,
        parents,
        sources: sources.files,
    })
}

impl Prepared {
    pub(crate) fn finish_hashes(
        &mut self,
        cancelled: &AtomicBool,
        mut checked: impl FnMut(u64, u64),
    ) -> Result<()> {
        let total = self.bytes;
        let mut done = 0;
        checked(done, total);
        let mut tick = |count| {
            ensure!(
                !cancelled.load(Ordering::Relaxed),
                "Transfer preparation canceled"
            );
            if count > 0 {
                done += count;
                checked(done, total);
            }
            Ok(())
        };
        self.manifest.stream_id = None;
        let manifest = &mut self.manifest;
        let mut remaining_checkpoints = resume::MAX_CHECKPOINTS;
        let mut buffer = vec![0; CHUNK];
        for (index, (entry, source)) in manifest
            .roots
            .iter_mut()
            .flat_map(|root| root.entries.iter_mut())
            .zip(&mut self.sources)
            .enumerate()
        {
            let (Kind::File { bytes, sha256 }, Some(source)) = (&mut entry.kind, source) else {
                continue;
            };
            let interval = resume::interval(*bytes, remaining_checkpoints);
            let (hash, checkpoints) = hash_source(source, interval, &mut buffer, &mut tick)
                .with_context(|| format!("Cannot prepare {}", display_path(&source.path)))?;
            *sha256 = hash;
            if !checkpoints.is_empty() {
                remaining_checkpoints -= checkpoints.len();
                manifest.checkpoints.insert(
                    index,
                    Checkpoints {
                        interval,
                        digests: checkpoints
                            .iter()
                            .map(|state| hex_digest(state.clone().finish()))
                            .collect(),
                    },
                );
                source.checkpoint_states = checkpoints;
            }
        }
        describe(manifest)?;
        Ok(())
    }
}

fn scan(
    path: &Path,
    relative: Vec<String>,
    root: &mut Root,
    sources: &mut SourceScan,
    cancelled: &AtomicBool,
    scanned: &mut impl FnMut(usize, u64),
) -> Result<()> {
    ensure!(
        !cancelled.load(Ordering::Relaxed),
        "Transfer preparation canceled"
    );
    ensure!(relative.len() <= MAX_DEPTH, "Folder is nested too deeply");
    ensure!(
        sources.files.len() + sources.skipped.len() < MAX_ENTRIES,
        "Too many items"
    );
    let metadata = fs::symlink_metadata(path)?;
    let modified = Modified::from(&metadata);
    if is_link(&metadata) {
        sources
            .skipped
            .push(format!("{} (link)", raw_wire_path(&root.name, &relative)));
    } else if metadata.is_dir() {
        if is_staging(path) {
            sources.skipped.push(format!(
                "{} (transfer staging data)",
                raw_wire_path(&root.name, &relative)
            ));
            return Ok(());
        }
        root.entries.push(Entry {
            relative: relative.clone(),
            kind: Kind::Directory,
            modified,
        });
        sources.files.push(None);
        let available = MAX_ENTRIES - sources.files.len() - sources.skipped.len();
        let mut children = Vec::new();
        for child in fs::read_dir(path)? {
            ensure!(children.len() < available, "Too many items");
            ensure!(
                !cancelled.load(Ordering::Relaxed),
                "Transfer preparation canceled"
            );
            children.push(child?);
        }
        children.sort_by_cached_key(fs::DirEntry::file_name);
        for child in children {
            let name = child.file_name();
            let Some(name) = name.to_str() else {
                ensure!(
                    sources.files.len() + sources.skipped.len() < MAX_ENTRIES,
                    "Too many items"
                );
                sources.skipped.push(format!(
                    "{}/{} (filename is not UTF-8)",
                    raw_wire_path(&root.name, &relative),
                    name.to_string_lossy()
                ));
                continue;
            };
            let mut child_relative = relative.clone();
            child_relative.push(name.to_string());
            scan(
                &child.path(),
                child_relative,
                root,
                sources,
                cancelled,
                scanned,
            )?;
        }
    } else if metadata.is_file() {
        let bytes = metadata.len();
        sources.bytes = sources
            .bytes
            .checked_add(bytes)
            .context("Transfer size overflow")?;
        root.entries.push(Entry {
            relative,
            kind: Kind::File {
                bytes,
                sha256: String::new(),
            },
            modified,
        });
        sources.files.push(Some(Source {
            path: path.to_path_buf(),
            stamp: FileStamp::of(&metadata),
            checkpoint_states: Vec::new(),
        }));
        sources.file_count += 1;
        scanned(sources.file_count, sources.bytes);
    } else {
        sources.skipped.push(format!(
            "{} (special file)",
            raw_wire_path(&root.name, &relative)
        ));
    }
    Ok(())
}

fn hash_source(
    source: &Source,
    interval: u64,
    buffer: &mut [u8],
    mut checked: impl FnMut(u64) -> Result<()>,
) -> Result<(String, Vec<digest::Context>)> {
    checked(0)?;
    let mut file = source.open()?;
    let mut hasher = digest::Context::new(&digest::SHA256);
    let mut checkpoints = Vec::new();
    let mut remaining = source.stamp.bytes;
    while remaining > 0 {
        let length = remaining.min(interval);
        copy_hashed(
            &mut file,
            &mut io::sink(),
            length,
            buffer,
            &mut hasher,
            &mut checked,
        )?;
        remaining -= length;
        if remaining > 0 {
            checkpoints.push(hasher.clone());
        }
    }
    source.verify_path()?;
    Ok((hex_digest(hasher.finish()), checkpoints))
}
