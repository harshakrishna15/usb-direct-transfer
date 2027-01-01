//! Receive into private staging, journal publication and acknowledge the receipt.
use super::{
    CopyProgress, Kind, MAX_ENTRIES, Manifest, PUBLISHED, Pending, ReadWrite, ResumeVerification,
    Root, STAGING_DIRECTORY, STAGING_MARKER, Summary, delta, describe, directory_exists,
    display_name, display_path, hex_digest, is_digest, is_directory, is_false, is_regular,
    matches_file, metadata_if_present,
    names::{compatible_name, numbered_name},
    no_follow, open_regular, path_exists, payload, preparing_pulse, rename_noreplace,
    require_directory, resume, staging_batch, streaming, sync_directory, validate_local_component,
    wire_path, write_integer,
};
use anyhow::{Context, Result, bail, ensure};
use ring::digest;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PUBLICATION_BATCH_SIZE: usize = 32;
const STATE_VERSION: u32 = 1;

struct FileRequest<'a> {
    index: usize,
    path: PathBuf,
    bytes: u64,
    sha256: &'a str,
    prefix: Option<resume::VerifiedPrefix>,
    offset: u64,
    basis: Option<delta::Basis>,
}

pub(crate) struct Destination {
    pub(super) directory: PathBuf,
    base: PathBuf,
    // Hold the staging lock through publication and receipt confirmation.
    _lock: StagingLock,
}

impl Destination {
    pub(crate) fn open(to: &Path) -> Result<Self> {
        let (directory, base) = staging_base(to, true)
            .with_context(|| format!("Cannot prepare {} for receiving", display_path(to)))?;
        let lock = lock_staging(&base)?;
        Ok(Self {
            directory,
            base,
            _lock: lock,
        })
    }

    pub(crate) fn has_prehashed_progress(&self, manifest: &Manifest) -> Result<bool> {
        if !manifest.is_streaming() || directory_exists(&self.base.join(manifest.id()?))? {
            return Ok(false);
        }
        // Older journals did not record the source selection. Match the saved
        // layout and sizes before asking for hashes. Only the content-based
        // staging key can ultimately select and reuse an older journal.
        for candidate in fs::read_dir(&self.base)? {
            let candidate = candidate?;
            if !candidate.file_type()?.is_dir()
                || !candidate.file_name().to_str().is_some_and(is_digest)
            {
                continue;
            }
            let stage = candidate.path();
            let Ok(state) = read_state(&stage) else {
                continue;
            };
            if !state.streaming
                && validate_state(&state, manifest).is_ok()
                && legacy_progress_matches(&self.directory, &stage, &state, manifest)
                    .unwrap_or(false)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(crate) fn receive(
    stream: &mut impl ReadWrite,
    manifest: &Manifest,
    to: &Destination,
    cancelled: &AtomicBool,
    mut resume: ResumeVerification<impl FnMut(u64, u64)>,
    mut progress: impl FnMut(CopyProgress),
) -> Result<Summary> {
    let total = describe(manifest)?;
    let Destination {
        directory, base, ..
    } = to;
    let stage = base.join(manifest.id()?);
    let mut next_pulse = Instant::now() + Duration::from_secs(1);
    let mut tick = || preparing_pulse(stream, &mut next_pulse, cancelled);
    tick()?;
    let existing_stage = directory_exists(&stage)?;
    let mut state = if existing_stage {
        read_state(&stage)?
    } else {
        initialize_stage(base, &stage, manifest, &mut tick)?
    };
    validate_state(&state, manifest)?;
    if existing_stage {
        remove_temporary_entries(&stage, ".partial-")?;
        remove_temporary_entries(&stage, ".state-")?;
    }
    let mut summary = Summary {
        skipped: manifest
            .skipped
            .iter()
            .map(|line| display_name(line))
            .collect(),
        ..Summary::default()
    };
    let mut staged_roots = Vec::new();
    let mut files = Vec::new();
    let mut next_index = 0;
    for (index, root) in manifest.roots.iter().enumerate() {
        let staged_root = stage_item(&stage, index);
        let is_staged = path_exists(&staged_root)?;
        let saved_root = if is_staged {
            staged_roots.push(index);
            staged_root
        } else {
            let saved = state.published[index].as_deref().with_context(|| {
                format!("Staging data for {} is missing", display_name(&root.name))
            })?;
            directory.join(saved)
        };
        let mut directories: HashMap<&[String], PathBuf> = HashMap::new();
        for (entry, mapped) in root.entries.iter().zip(&state.paths[index]) {
            let file_index = next_index;
            next_index += 1;
            tick()?;
            let saved_path = match mapped.split_last() {
                Some((name, parent)) => directories
                    .get(parent)
                    .context("Missing staged parent directory")?
                    .join(name),
                None => saved_root.clone(),
            };
            if let Kind::File { bytes, sha256 } = &entry.kind {
                files.push(StagedFile {
                    index: file_index,
                    path: saved_path,
                    bytes: *bytes,
                    sha256,
                    is_staged,
                    basis: None,
                });
            } else {
                require_directory(&saved_path)?;
                directories.insert(mapped, saved_path);
            }
        }
    }
    let mut input = payload::Receiver::new(stream, manifest.deflate_1m, cancelled);
    let duplicates = delta::receive(
        &mut input,
        directory,
        manifest,
        &state,
        &mut files,
        &mut resume,
    )?;
    staged_roots.retain(|index| duplicates.roots.binary_search(index).is_err());
    for &index in &duplicates.roots {
        state.published[index] = Some(manifest.roots[index].name.clone());
    }
    if manifest.is_streaming() {
        streaming::receive(
            &mut input,
            &stage,
            files,
            total,
            existing_stage.then_some(resume),
            &mut progress,
        )?;
    } else {
        receive_prehashed_files(&mut input, &stage, manifest, files, total, &mut progress)?;
    }
    summary.reused_bytes = duplicates.bytes() + input.reused_bytes;

    let mut tick = || preparing_pulse(stream, &mut next_pulse, cancelled);
    tick()?;
    duplicates.verify(&mut tick)?;
    let mut reserved = HashSet::new();
    let mut choices_by_name = HashMap::new();
    for &index in &staged_roots {
        let root = &manifest.roots[index];
        let staged_root = stage_item(&stage, index);
        for (entry, mapped) in root.entries.iter().zip(&state.paths[index]).rev() {
            tick()?;
            let path = checked_path(&staged_root, mapped)?;
            if entry.modified.apply(&path).is_err() {
                summary.skipped.push(format!(
                    "{} (modification time could not be preserved)",
                    wire_path(&root.name, &entry.relative)
                ));
            }
        }
        let folder = matches!(root.entries[0].kind, Kind::Directory);
        let choices = choices_by_name
            .entry((compatible_name(&root.name), folder))
            .or_insert_with_key(|(name, folder)| publication_names(name.clone(), *folder));
        let name = unclaimed_name(
            directory,
            root,
            choices,
            |candidate| reserved.contains(candidate),
            &mut tick,
        )?;
        reserved.insert(name.clone());
        state.published[index] = Some(name);
    }
    if staged_roots.len() < manifest.roots.len() {
        // A previous process may have stopped between a rename and its sync.
        sync_publication(directory, &stage)?;
    }
    if !staged_roots.is_empty() || !duplicates.roots.is_empty() {
        // The journal records every destination before any staged item moves.
        // The source's presence distinguishes planned items from published ones.
        write_state(&stage, &state)?;
    }

    // Only retire our own placeholders, after the journal points to the
    // verified existing copies. Never rename or change their metadata.
    for &index in &duplicates.roots {
        tick()?;
        rename_noreplace(
            &stage_item(&stage, index),
            &stage.join(format!(".partial-duplicate-{index}")),
        )?;
    }
    if !duplicates.roots.is_empty() {
        sync_directory(&stage)?;
    }

    for group in staged_roots.chunks(PUBLICATION_BATCH_SIZE) {
        publish_group(
            directory,
            &stage,
            &mut state,
            &manifest.roots,
            group,
            &mut tick,
        )?;
    }

    for (index, root) in manifest.roots.iter().enumerate() {
        tick()?;
        let saved = state.published[index]
            .as_deref()
            .context("Missing saved name")?;
        for (entry, mapped) in root.entries.iter().zip(&state.paths[index]) {
            let original_name = entry
                .relative
                .last()
                .map_or(root.name.as_str(), String::as_str);
            let saved_name = mapped.last().map_or(saved, String::as_str);
            if original_name != saved_name {
                let original = wire_path(&root.name, &entry.relative);
                let published = wire_path(saved, mapped);
                summary.renamed.push(format!("{original} -> {published}"));
            }
        }
    }
    duplicates.verify(&mut tick)?;
    tick()?;
    write_integer(stream, PUBLISHED)?;
    stream.flush()?;
    // Keep the publication journal until the sender confirms receipt. A dropped
    // receipt can then be retried without creating a second copy of any item.
    Ok(summary)
}

pub(super) struct StagedFile<'a> {
    pub(super) index: usize,
    pub(super) path: PathBuf,
    pub(super) bytes: u64,
    pub(super) sha256: &'a str,
    pub(super) is_staged: bool,
    pub(super) basis: Option<delta::Basis>,
}

fn receive_prehashed_files(
    input: &mut payload::Receiver<impl ReadWrite>,
    stage: &Path,
    manifest: &Manifest,
    files: Vec<StagedFile<'_>>,
    total: u64,
    mut progress: impl FnMut(CopyProgress),
) -> Result<()> {
    let mut requests = Vec::new();
    let mut remaining = 0;
    let cancelled = input.cancelled;
    let stream = &mut *input.wire;
    let buffer = &mut input.buffer;
    let mut next_pulse = Instant::now() + Duration::from_secs(1);
    let mut tick = || preparing_pulse(stream, &mut next_pulse, cancelled);
    for StagedFile {
        index,
        path,
        bytes,
        sha256,
        is_staged,
        basis,
    } in files
    {
        tick()?;
        if matches_file(&path, bytes, sha256, buffer, &mut tick)? {
            continue;
        }
        ensure!(
            is_staged,
            "Previously published data changed: {}",
            display_path(&path)
        );
        let part = resume::path(stage, index);
        if bytes <= staging_batch::MAX_SMALL_FILE
            && staging_batch::recover(&part, &path, bytes, sha256, buffer, &mut tick)?
        {
            continue;
        }
        let (prefix, offset) = if let Some(checkpoints) = manifest.checkpoints.get(&index) {
            let prefix = checkpoints.verify_saved(&part, buffer, &mut tick)?;
            let offset = prefix
                .as_ref()
                .map_or(Ok(0), |prefix| checkpoints.offset(prefix.checkpoint))?;
            (prefix, offset)
        } else {
            (None, 0)
        };
        requests.push(FileRequest {
            index,
            path,
            bytes,
            sha256,
            prefix,
            offset,
            basis,
        });
        remaining += bytes - offset;
    }

    {
        let mut writer = io::BufWriter::new(&mut *stream);
        // Older peers never advertise checkpoints, so they receive the
        // original index-only request format.
        // A small identical member of a changed folder still needs a local
        // copy in the new tree. The offer already supplies its full checksum.
        let network = requests
            .iter()
            .filter(|request| !request.basis.as_ref().is_some_and(delta::Basis::local_only));
        let resuming = network.clone().any(|request| request.prefix.is_some());
        if resuming {
            write_integer(&mut writer, resume::REQUESTS_WITH_CHECKPOINTS)?;
        }
        write_integer(&mut writer, network.clone().count())?;
        for request in network {
            write_integer(&mut writer, request.index)?;
            if resuming {
                let checkpoint = request
                    .prefix
                    .as_ref()
                    .map_or(0, |prefix| prefix.checkpoint);
                write_integer(&mut writer, checkpoint)?;
            }
        }
        writer.flush()?;
    }
    let mut copy = CopyProgress::start(total - remaining, total, &mut progress);
    let mut small_files = staging_batch::Batch::default();
    let received = (|| -> Result<()> {
        for request in requests {
            ensure!(!cancelled.load(Ordering::Relaxed), "Download canceled");
            let keep_partial = manifest.checkpoints.contains_key(&request.index);
            let copied = copy.copying(request.index, request.offset, &mut progress);
            receive_file(
                input,
                stage,
                request,
                keep_partial,
                &mut small_files,
                copied,
            )?;
        }
        Ok(())
    })();
    // Preserve the verified members of the final group on interruption too.
    received.and(small_files.flush(stage))
}

fn receive_file(
    input: &mut payload::Receiver<impl ReadWrite>,
    stage: &Path,
    request: FileRequest<'_>,
    keep_partial: bool,
    small_files: &mut staging_batch::Batch,
    copied: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    let FileRequest {
        index,
        path,
        bytes,
        sha256,
        prefix,
        offset,
        basis,
    } = request;
    let grouped = !keep_partial && bytes <= staging_batch::MAX_SMALL_FILE;
    if !grouped {
        small_files.flush(stage)?;
    }
    let verify = |actual: &str| -> Result<()> {
        ensure!(
            actual == sha256,
            "Checksum mismatch for {}",
            display_path(&path)
        );
        Ok(())
    };
    if keep_partial {
        let part = resume::path(stage, index);
        let mut file = resume::open(&part)?;
        let mut hasher = match prefix {
            Some(prefix) => {
                prefix.require_unchanged(&file.metadata()?)?;
                prefix.hasher
            }
            None => digest::Context::new(&digest::SHA256),
        };
        file.set_len(offset)?;
        file.seek(SeekFrom::Start(offset))?;
        input.file(
            &mut file,
            bytes - offset,
            basis.as_ref().map(|b| (b, offset)),
            &mut hasher,
            copied,
        )?;
        verify(&hex_digest(hasher.finish()))?;
        file.sync_all()?;
        drop(file);
        fs::rename(part, &path)?;
    } else {
        let mut part = tempfile::Builder::new()
            .prefix(".partial-")
            .tempfile_in(stage)?;
        let mut hasher = digest::Context::new(&digest::SHA256);
        input.file(
            part.as_file_mut(),
            bytes,
            basis.as_ref().map(|b| (b, 0)),
            &mut hasher,
            copied,
        )?;
        verify(&hex_digest(hasher.finish()))?;
        if grouped {
            return small_files.add(stage, index, path, part);
        }
        part.as_file().sync_all()?;
        part.persist(&path).map_err(|error| error.error)?;
    }
    sync_directory(path.parent().context("Missing staging parent")?)
}

pub(crate) fn confirm_receipt(to: &Destination, manifest: &Manifest) -> Result<()> {
    let base = &to.base;
    verify_marker(base)?;
    let stage = base.join(manifest.id()?);
    if !directory_exists(&stage)? {
        return Ok(());
    }
    let state = read_state(&stage)?;
    validate_state(&state, manifest)?;
    for (index, destination) in state.published.iter().enumerate() {
        ensure!(
            destination.is_some() && !path_exists(&stage_item(&stage, index))?,
            "Cannot clear the publication journal for an unfinished transfer"
        );
    }
    fs::remove_dir_all(&stage)?;
    sync_directory(base)
}

pub fn pending(to: &Path) -> Result<Vec<Pending>> {
    let (_, base) = staging_base(to, false)?;
    if !directory_exists(&base)? {
        return Ok(Vec::new());
    }
    verify_marker(&base)?;
    let mut items = Vec::new();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if is_digest(&id) && metadata_if_present(&path)?.is_some_and(|meta| is_directory(&meta)) {
            let (bytes, partial_bytes) = staged_bytes(&path, true)?;
            items.push(Pending {
                id,
                bytes,
                partial_bytes,
            });
        }
    }
    items.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(items)
}

pub fn discard(to: &Path, id: &str) -> Result<()> {
    ensure!(is_digest(id), "Expected a full pending transfer ID");
    let (_, base) = staging_base(to, false)?;
    verify_marker(&base)?;
    let _lock = lock_staging(&base)?;
    let stage = base.join(id);
    require_directory(&stage)?;
    read_state(&stage)?;
    fs::remove_dir_all(stage)?;
    sync_directory(&base)
}

#[derive(Serialize, Deserialize)]
pub(super) struct State {
    version: u32,
    pub(super) paths: Vec<Vec<Vec<String>>>,
    pub(super) published: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "is_false")]
    streaming: bool,
}

pub(super) fn initialize_stage(
    base: &Path,
    stage: &Path,
    manifest: &Manifest,
    mut tick: impl FnMut() -> Result<()>,
) -> Result<State> {
    remove_temporary_entries(base, ".initial-")?;
    let temp = tempfile::Builder::new()
        .prefix(".initial-")
        .tempdir_in(base)?;
    let mut state = State {
        version: STATE_VERSION,
        paths: Vec::new(),
        published: vec![None; manifest.roots.len()],
        streaming: manifest.is_streaming(),
    };
    for (index, root) in manifest.roots.iter().enumerate() {
        let item = stage_item(temp.path(), index);
        let mut paths = Vec::new();
        let mut mapped_paths = HashMap::new();
        for entry in &root.entries {
            tick()?;
            let folder = matches!(entry.kind, Kind::Directory);
            let mapped = if let Some((component, parent)) = entry.relative.split_last() {
                let parent: &Vec<String> = &mapped_paths[parent];
                let parent_path = checked_path(&item, parent)?;
                let name = reserve_name(&parent_path, component, folder)?;
                let mut relative = parent.clone();
                relative.push(name);
                relative
            } else {
                create_item(&item, folder)?;
                Vec::new()
            };
            mapped_paths.insert(entry.relative.as_slice(), mapped.clone());
            paths.push(mapped);
        }
        state.paths.push(paths);
    }
    write_state(temp.path(), &state)?;
    rename_noreplace(temp.path(), stage)?;
    sync_directory(base)?;
    Ok(state)
}

fn validate_state(state: &State, manifest: &Manifest) -> Result<()> {
    ensure!(state.version == STATE_VERSION, "Unsupported staging format");
    ensure!(
        state.paths.len() == manifest.roots.len() && state.published.len() == manifest.roots.len(),
        "Corrupted staging state"
    );
    for (paths, root) in state.paths.iter().zip(&manifest.roots) {
        ensure!(
            paths.len() == root.entries.len(),
            "Corrupted staged path count"
        );
        let mut parents = HashMap::new();
        let mut unique_paths = HashSet::new();
        for (entry, mapped) in root.entries.iter().zip(paths) {
            ensure!(
                mapped.len() == entry.relative.len(),
                "Corrupted staged path"
            );
            if let (Some((_, source_parent)), Some((name, saved_parent))) =
                (entry.relative.split_last(), mapped.split_last())
            {
                validate_local_component(name)?;
                ensure!(
                    parents.get(source_parent) == Some(&saved_parent),
                    "Corrupted staged parent"
                );
            }
            ensure!(
                unique_paths.insert(mapped.as_slice()),
                "Duplicate staged file"
            );
            parents.insert(entry.relative.as_slice(), mapped.as_slice());
        }
    }
    for saved in state.published.iter().flatten() {
        validate_local_component(saved)?;
        ensure!(saved != STAGING_DIRECTORY, "Invalid saved destination");
    }
    Ok(())
}

fn legacy_progress_matches(
    destination: &Path,
    stage: &Path,
    state: &State,
    manifest: &Manifest,
) -> Result<bool> {
    let mut file_index = 0;
    let mut has_progress = false;
    for (index, root) in manifest.roots.iter().enumerate() {
        let mut location = stage_item(stage, index);
        if let Some(saved) = &state.published[index] {
            if !saved_name_matches(&root.name, saved, &root.entries[0].kind) {
                return Ok(false);
            }
            if !path_exists(&location)? {
                location = destination.join(saved);
            }
        }
        for (entry, mapped) in root.entries.iter().zip(&state.paths[index]) {
            let index = file_index;
            file_index += 1;
            if let Some((original, actual)) = entry.relative.last().zip(mapped.last())
                && !saved_name_matches(original, actual, &entry.kind)
            {
                return Ok(false);
            }
            if let Kind::File { bytes, .. } = &entry.kind {
                let path = match checked_path(&location, mapped) {
                    Ok(path) => path,
                    Err(_) => return Ok(false),
                };
                for (path, partial) in [(path, false), (resume::path(stage, index), true)] {
                    if let Some(metadata) = metadata_if_present(&path)?
                        && is_regular(&metadata)
                        && metadata.len() > 0
                    {
                        let size_matches = if partial {
                            metadata.len() <= *bytes
                        } else {
                            metadata.len() == *bytes
                        };
                        if !size_matches {
                            return Ok(false);
                        }
                        has_progress = true;
                    }
                }
            }
        }
    }
    Ok(has_progress)
}

fn saved_name_matches(original: &str, saved: &str, kind: &Kind) -> bool {
    let original = compatible_name(original);
    let folder = matches!(kind, Kind::Directory);
    saved == numbered_name(&original, folder, 1)
        || saved.match_indices(" (").any(|(offset, _)| {
            saved[offset + 2..]
                .split_once(')')
                .and_then(|(copy, _)| copy.parse::<usize>().ok())
                .is_some_and(|copy| {
                    (2..=MAX_ENTRIES).contains(&copy)
                        && saved == numbered_name(&original, folder, copy)
                })
        })
}

fn publication_names(name: String, folder: bool) -> impl Iterator<Item = String> {
    (1..=MAX_ENTRIES).map(move |copy| numbered_name(&name, folder, copy))
}

fn unclaimed_name(
    directory: &Path,
    root: &Root,
    choices: impl Iterator<Item = String>,
    reserved: impl Fn(&str) -> bool,
    mut tick: impl FnMut() -> Result<()>,
) -> Result<String> {
    for name in choices {
        tick()?;
        if !reserved(&name) && !path_exists(&directory.join(&name))? {
            return Ok(name);
        }
    }
    bail!("Too many items share the name {}", display_name(&root.name))
}

pub(super) fn publish_group(
    directory: &Path,
    stage: &Path,
    state: &mut State,
    roots: &[Root],
    indices: &[usize],
    mut tick: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut moved = false;
    let published = (|| -> Result<()> {
        for &index in indices {
            let root = &roots[index];
            let source = stage_item(stage, index);
            let mut choices = None;
            loop {
                tick()?;
                let destination = directory.join(
                    state.published[index]
                        .as_deref()
                        .context("Missing destination in the publication journal")?,
                );
                match rename_noreplace(&source, &destination) {
                    Ok(()) => {
                        moved = true;
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        // The journal write also syncs the staging directory.
                        // Flush earlier destinations before writing a new name.
                        if moved {
                            sync_publication(directory, stage)?;
                            moved = false;
                        }
                        let choices = choices.get_or_insert_with(|| {
                            publication_names(
                                compatible_name(&root.name),
                                matches!(root.entries[0].kind, Kind::Directory),
                            )
                        });
                        let name = unclaimed_name(directory, root, choices, |_| false, &mut tick)?;
                        state.published[index] = Some(name);
                        write_state(stage, state)?;
                    }
                    Err(error) => {
                        return Err(error).context("Cannot safely publish the received item");
                    }
                }
            }
        }
        Ok(())
    })();
    // Finish syncing the names that moved if cancellation or an error stopped
    // the rest of the group. The journal still covers the entire batch.
    let synced = if moved {
        sync_publication(directory, stage)
    } else {
        Ok(())
    };
    published.and(synced)
}

fn sync_publication(directory: &Path, stage: &Path) -> Result<()> {
    sync_directory(directory)?;
    sync_directory(stage)
}

pub(super) fn stage_item(stage: &Path, index: usize) -> PathBuf {
    stage.join(index.to_string())
}

pub(super) fn write_state(stage: &Path, state: &State) -> Result<()> {
    let mut temp = tempfile::Builder::new()
        .prefix(".state-")
        .tempfile_in(stage)?;
    {
        let mut writer = io::BufWriter::new(temp.as_file_mut());
        serde_json::to_writer(&mut writer, state)?;
        writer.flush()?;
    }
    temp.as_file().sync_all()?;
    temp.persist(stage.join("state.json"))
        .map_err(|error| error.error)?;
    sync_directory(stage)
}

fn read_state(stage: &Path) -> Result<State> {
    let file = open_regular(&stage.join("state.json"))?;
    Ok(serde_json::from_reader(io::BufReader::new(file))?)
}

pub(super) fn staging_base(to: &Path, create: bool) -> Result<(PathBuf, PathBuf)> {
    let directory = to.canonicalize().with_context(|| {
        format!(
            "Choose an existing destination folder: {}",
            display_path(to)
        )
    })?;
    require_directory(&directory)?;
    let base = directory.join(STAGING_DIRECTORY);
    if create && !directory_exists(&base)? {
        let temp = tempfile::Builder::new()
            .prefix(".usb-direct-initial-")
            .tempdir_in(&directory)?;
        let mut marker = File::create_new(temp.path().join("format"))?;
        marker.write_all(STAGING_MARKER)?;
        marker.sync_all()?;
        drop(marker);
        sync_directory(temp.path())?;
        match rename_noreplace(temp.path(), &base) {
            Ok(()) => sync_directory(&directory)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => {
                return Err(error).context("Cannot create the destination staging folder");
            }
        }
    }
    if create {
        verify_marker(&base)?;
    }
    Ok((directory, base))
}

pub(super) fn is_staging(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == STAGING_DIRECTORY)
        && verify_marker(path).is_ok()
}

fn verify_marker(base: &Path) -> Result<()> {
    require_directory(base)?;
    let marker = open_regular(&base.join("format"))
        .with_context(|| format!("Unrecognized staging folder {}", display_path(base)))?;
    let mut contents = Vec::new();
    marker
        .take(STAGING_MARKER.len() as u64 + 1)
        .read_to_end(&mut contents)?;
    ensure!(
        contents == STAGING_MARKER,
        "Unrecognized staging folder {}",
        display_path(base)
    );
    Ok(())
}

struct StagingLock(File);

impl Drop for StagingLock {
    fn drop(&mut self) {
        // A concurrent adapter scan can briefly inherit the file description
        // between fork and exec. Release the lock when this operation ends.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn lock_staging(base: &Path) -> Result<StagingLock> {
    require_directory(base)?;
    let path = base.join("lock");
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    no_follow(&mut options);
    let lock = options.open(&path)?;
    ensure!(is_regular(&lock.metadata()?), "Invalid staging lock");
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("This destination is busy with another transfer")?;
    Ok(StagingLock(lock))
}

fn remove_temporary_entries(directory: &Path, prefix: &str) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if is_directory(&metadata) {
            fs::remove_dir_all(entry.path())?;
        } else if is_regular(&metadata) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn staged_bytes(path: &Path, stage_root: bool) -> Result<(u64, u64)> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(error) => return Err(error.into()),
    };
    let mut size = 0_u64;
    let mut partial_size = 0_u64;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let partial = stage_root && resume::is_partial_file(&name);
        // Numbered roots contain verified files. Keep the partial files'
        // size separate from those and ignore abandoned temporary files.
        if stage_root && !partial && !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let path = entry.path();
        let Some(metadata) = metadata_if_present(&path)? else {
            continue;
        };
        if partial {
            if is_regular(&metadata) {
                partial_size = partial_size.saturating_add(metadata.len());
            }
        } else if is_directory(&metadata) {
            size = size.saturating_add(staged_bytes(&path, false)?.0);
        } else if is_regular(&metadata) {
            size = size.saturating_add(metadata.len());
        }
    }
    Ok((size, partial_size))
}

fn checked_path(root: &Path, mapped: &[String]) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for component in mapped {
        require_directory(&path)?;
        validate_local_component(component)?;
        path.push(component);
    }
    Ok(path)
}

fn reserve_name(parent: &Path, original: &str, folder: bool) -> Result<String> {
    let base = compatible_name(original);
    for copy in 1..=MAX_ENTRIES {
        let name = numbered_name(&base, folder, copy);
        let candidate = parent.join(&name);
        match create_item(&candidate, folder) {
            Ok(()) => return Ok(name),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    || path_exists(&candidate).unwrap_or(false) =>
            {
                continue;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Cannot stage {}", display_path(&candidate)));
            }
        }
    }
    bail!("Too many items share the name {}", display_name(original))
}

fn create_item(path: &Path, folder: bool) -> io::Result<()> {
    if folder {
        fs::create_dir(path)
    } else {
        File::create_new(path).map(drop)
    }
}

#[cfg(all(test, unix))]
#[test]
fn a_childs_inherited_descriptor_cannot_delay_the_next_transfer() -> Result<()> {
    let to = tempfile::tempdir()?;
    let first = Destination::open(to.path())?;
    // A concurrently spawned process can hold this duplicate until exec.
    let _inherited = first._lock.0.try_clone()?;
    assert!(Destination::open(to.path()).is_err());
    drop(first);
    let _retry = Destination::open(to.path())?;
    Ok(())
}
