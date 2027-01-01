//! Receive into private staging, journal publication and acknowledge the receipt.
use super::{
    CopyProgress, Kind, Manifest, PUBLISHED, Pending, ReadWrite, ResumeVerification,
    STAGING_DIRECTORY, STAGING_MARKER, Summary, delta, describe, directory_exists, display_name,
    display_path, hex_digest, is_digest, is_directory, is_regular,
    journal::{
        self, Start, State, legacy_progress_matches, read_state, stage_item, validate_state,
    },
    matches_file, metadata_if_present, no_follow, open_regular, path_exists, payload,
    preparing_pulse,
    publication::Publication,
    rename_noreplace, require_directory, resume, staging_batch, streaming, sync_directory,
    write_integer,
};
use anyhow::{Context, Result, ensure};
use ring::digest;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
            let Ok(Some(state)) = read_state(&stage) else {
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
    let (mut state, start) = journal::open_or_create(base, &stage, manifest, &mut tick)?;
    let mut summary = Summary {
        skipped: manifest
            .skipped
            .iter()
            .map(|line| display_name(line))
            .collect(),
        ..Summary::default()
    };
    if matches!(start, Start::Restarted) {
        summary
            .skipped
            .push("Damaged transfer progress was set aside. Copied from the beginning.".into());
    }
    let (mut staged_roots, mut files) =
        staged_files(manifest, &state, directory, &stage, &mut tick)?;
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
    let mut staging = staging_batch::Batch::new(&stage, manifest);
    let resuming = matches!(start, Start::Resumed);
    if manifest.is_streaming() {
        streaming::receive(
            &mut input,
            &mut staging,
            files,
            total,
            resuming.then_some(resume),
            &mut progress,
        )?;
    } else {
        receive_prehashed_files(
            &mut input,
            &mut staging,
            manifest,
            files,
            total,
            resuming,
            &mut progress,
        )?;
    }
    summary.reused_bytes = duplicates.bytes() + input.reused_bytes;

    let mut tick = || preparing_pulse(stream, &mut next_pulse, cancelled);
    tick()?;
    let summary = Publication {
        directory,
        manifest,
        state,
        staged_roots,
        duplicates,
        staging,
        summary,
    }
    .finish(&mut tick)?;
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

fn staged_files<'a>(
    manifest: &'a Manifest,
    state: &State,
    directory: &Path,
    stage: &Path,
    mut tick: impl FnMut() -> Result<()>,
) -> Result<(Vec<usize>, Vec<StagedFile<'a>>)> {
    let mut staged_roots = Vec::new();
    let mut files = Vec::new();
    let mut next_index = 0;
    for (index, root) in manifest.roots.iter().enumerate() {
        let staged_root = stage_item(stage, index);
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
    Ok((staged_roots, files))
}

fn receive_prehashed_files(
    input: &mut payload::Receiver<impl ReadWrite>,
    staging: &mut staging_batch::Batch<'_>,
    manifest: &Manifest,
    files: Vec<StagedFile<'_>>,
    total: u64,
    resuming: bool,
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
        // New stages contain only empty placeholders. Avoid opening every
        // one, but still verify empty files against the advertised digest.
        if (resuming || bytes == 0)
            && let Some(verified) = matches_file(&path, bytes, sha256, buffer, &mut tick)?
        {
            staging.record(index, &verified, is_staged)?;
            continue;
        }
        ensure!(
            is_staged,
            "Previously published data changed: {}",
            display_path(&path)
        );
        if resuming
            && bytes <= staging_batch::MAX_SMALL_FILE
            && staging.recover(index, &path, bytes, sha256, buffer, &mut tick)?
        {
            continue;
        }
        let (prefix, offset) =
            if resuming && let Some(checkpoints) = manifest.checkpoints.get(&index) {
                let part = resume::path(staging.stage, index);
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
    let received = (|| -> Result<()> {
        for request in requests {
            ensure!(!cancelled.load(Ordering::Relaxed), "Download canceled");
            let keep_partial = manifest.checkpoints.contains_key(&request.index);
            let copied = copy.copying(request.index, request.offset, &mut progress);
            receive_file(input, staging, request, keep_partial, copied)?;
        }
        Ok(())
    })();
    // Preserve the verified members of the final group on interruption too.
    received.and(staging.flush())
}

fn receive_file(
    input: &mut payload::Receiver<impl ReadWrite>,
    staging: &mut staging_batch::Batch<'_>,
    request: FileRequest<'_>,
    keep_partial: bool,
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
    let stage = staging.stage;
    let grouped = !keep_partial && bytes <= staging_batch::MAX_SMALL_FILE;
    if !grouped {
        staging.flush()?;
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
        let mut output = staging_batch::PartWriter::new(&file)?;
        input.file(
            &mut output,
            bytes - offset,
            basis.as_ref().map(|b| (b, offset)),
            &mut hasher,
            copied,
        )?;
        verify(&hex_digest(hasher.finish()))?;
        output.check()?;
        staging.finish_part(index, &file, &path)?;
    } else {
        let part = tempfile::Builder::new()
            .prefix(".partial-")
            .tempfile_in(stage)?;
        let mut hasher = digest::Context::new(&digest::SHA256);
        let mut output = staging_batch::PartWriter::new(part.as_file())?;
        input.file(
            &mut output,
            bytes,
            basis.as_ref().map(|b| (b, 0)),
            &mut hasher,
            copied,
        )?;
        verify(&hex_digest(hasher.finish()))?;
        output.check()?;
        staging.add(index, path, part)?;
        if !grouped {
            staging.flush()?;
        }
    }
    Ok(())
}

pub(crate) fn confirm_receipt(to: &Destination, manifest: &Manifest) -> Result<()> {
    let base = &to.base;
    verify_marker(base)?;
    let stage = base.join(manifest.id()?);
    if !directory_exists(&stage)? {
        return Ok(());
    }
    let state = read_state(&stage)?.context("Missing or damaged publication record")?;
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
    if read_state(&stage)?.is_none() {
        return journal::set_aside(&base, &stage);
    }
    fs::remove_dir_all(stage)?;
    sync_directory(&base)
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
        .is_some_and(|name| name.eq_ignore_ascii_case(STAGING_DIRECTORY))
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
