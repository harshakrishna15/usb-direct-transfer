mod delta;
mod items;
mod journal;
mod names;
mod payload;
mod publication;
mod receiver;
mod resume;
mod selection;
mod source;
mod staging_batch;
mod streaming;

use crate::stream::{ReadWrite, read_array};
use anyhow::{Context, Result, bail, ensure};
use filetime::FileTime;
pub use items::{ItemSize, TransferItem};
pub(crate) use names::display_name;
pub use names::display_path;
use names::{validate_component, validate_local_component, wire_path};
pub(crate) use receiver::{Destination, confirm_receipt, receive};
pub use receiver::{discard, pending};
use resume::Checkpoints;
use ring::digest;
pub use selection::{SelectedSource, SourceInspector};
use serde::{Deserialize, Serialize};
use source::Source;
pub(crate) use source::scan_selected;
#[cfg(test)]
pub(crate) use source::{prepare, prepare_with_preview, scan_batch};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const STAGING_DIRECTORY: &str = ".usb-direct-transfer";
const MAX_ENTRIES: usize = 100_000;
const MAX_DEPTH: usize = 128;
pub(crate) const MAX_FOLDER_LABEL: usize = 4096;
const CHUNK: usize = 1024 * 1024;
const STAGING_MARKER: &[u8] = b"usb-direct-transfer staging v1\n";
const PREPARING: usize = u32::MAX as usize;
const PUBLISHED: usize = 0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    roots: Vec<Root>,
    skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    checkpoints: BTreeMap<usize, Checkpoints>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream_id: Option<String>,
    // A wire option only. Never change the staging key or checkpoint offsets.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) deflate_1m: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) reuse_1m: bool,
    // Optional desktop display labels. Kept outside Root so they don't affect
    // the staging ID, validation of relative paths or file publication.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) source_folders: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Root {
    name: String,
    entries: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    relative: Vec<String>,
    kind: Kind,
    modified: Modified,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Kind {
    Directory,
    File { bytes: u64, sha256: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Modified {
    seconds: i64,
    nanoseconds: u32,
}

impl Modified {
    #[allow(deprecated)] // FileTime also handles timestamps before the Unix epoch on Windows.
    fn from(metadata: &Metadata) -> Self {
        let time = FileTime::from_last_modification_time(metadata);
        Self {
            seconds: time.unix_seconds(),
            nanoseconds: time.nanoseconds(),
        }
    }

    #[allow(deprecated)] // This sets timestamps on directories on both supported platforms.
    fn apply(self, path: &Path) -> io::Result<()> {
        filetime::set_file_mtime(
            path,
            FileTime::from_unix_time(self.seconds, self.nanoseconds),
        )
    }

    fn apply_file(self, file: &File) -> io::Result<()> {
        file.set_modified(FileTime::from_unix_time(self.seconds, self.nanoseconds).into())
    }
}

pub struct Prepared {
    pub manifest: Manifest,
    pub(crate) bytes: u64,
    // A local hint for the current connection. It must never affect file
    // identity, checkpoint selection or the serialized offer.
    pub(crate) usb3_speed: Option<crate::network::Usb3Speed>,
    parents: Vec<PathBuf>,
    sources: Vec<Option<Source>>,
}

/// A sampled position in the offer, using the same relative names on both ends.
#[derive(Debug)]
pub struct FileProgress {
    pub root: usize,
    pub path: String,
    pub number: usize,
    pub count: usize,
    pub done: u64,
    pub total: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct CopyProgress {
    pub done: u64,
    pub total: u64,
    // Manifest index and byte offset, including any verified prefix.
    pub file: Option<(usize, u64)>,
}

impl CopyProgress {
    fn start(done: u64, total: u64, report: &mut impl FnMut(Self)) -> Self {
        let initial = Self {
            done,
            total,
            file: None,
        };
        report(initial);
        initial
    }

    fn copying<'a>(
        &'a mut self,
        index: usize,
        mut offset: u64,
        report: &'a mut impl FnMut(Self),
    ) -> impl FnMut(u64) -> Result<()> + 'a {
        move |bytes| {
            self.done += bytes;
            offset += bytes;
            self.file = Some((index, offset));
            report(*self);
            Ok(())
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct OfferPreview {
    names: Vec<String>,
    pub bytes: u64,
}

impl OfferPreview {
    pub(crate) fn display_names(&self) -> Result<Vec<String>> {
        ensure!(
            (1..=MAX_ENTRIES).contains(&self.names.len()),
            "Invalid item count in transfer offer"
        );
        self.names
            .iter()
            .map(|name| {
                validate_component(name)?;
                Ok(display_name(name))
            })
            .collect()
    }

    pub(crate) fn verify(&self, manifest: &Manifest) -> Result<()> {
        let bytes = describe(manifest)?;
        ensure!(
            bytes == self.bytes
                && self
                    .names
                    .iter()
                    .eq(manifest.roots.iter().map(|root| &root.name)),
            "The prepared transfer differs from the approved offer"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    bytes: u64,
    modified: Modified,
    identity: FileIdentity,
}

impl FileStamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            bytes: metadata.len(),
            modified: Modified::from(metadata),
            identity: FileIdentity::from(metadata),
        }
    }

    // A rename can change Unix ctime, even when the file data is unchanged.
    // Only relax that comparison across a rename we performed ourselves.
    fn after_rename(self, previous: Self) -> bool {
        #[cfg(unix)]
        {
            self.bytes == previous.bytes
                && self.modified == previous.modified
                && self.identity.device == previous.identity.device
                && self.identity.inode == previous.identity.inode
        }
        #[cfg(not(unix))]
        {
            self == previous
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: i64,
    #[cfg(unix)]
    changed_nanos: i64,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

impl FileIdentity {
    fn from(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                changed: metadata.ctime(),
                changed_nanos: metadata.ctime_nsec(),
            }
        }
        #[cfg(not(unix))]
        Self {
            created: metadata
                .created()
                .ok()
                .filter(|created| *created >= std::time::SystemTime::UNIX_EPOCH),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Summary {
    pub renamed: Vec<String>,
    pub skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub additional_renamed: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub additional_skipped: usize,
    /// Original bytes verified against existing files in the destination.
    /// Excludes bytes saved by compression and partial transfer checkpoints.
    #[serde(default, skip_serializing_if = "is_zero_bytes")]
    pub reused_bytes: u64,
}

fn is_zero_bytes(bytes: &u64) -> bool {
    *bytes == 0
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone)]
pub struct Pending {
    pub id: String,
    pub bytes: u64,
    pub partial_bytes: u64,
}

impl Manifest {
    pub(crate) fn offer_compression(&mut self) {
        let eligible = self.entries().any(|entry| {
            matches!(entry.kind, Kind::File { bytes, .. } if bytes >= payload::MIN_BLOCK as u64)
        });
        self.deflate_1m = eligible;
    }

    pub(crate) fn is_streaming(&self) -> bool {
        self.stream_id.is_some()
    }

    pub(crate) fn verify_prehashed_offer(&self, final_offer: &Self) -> Result<()> {
        describe(final_offer)?;
        ensure!(
            !final_offer.is_streaming()
                && self.skipped == final_offer.skipped
                && self.roots.len() == final_offer.roots.len()
                && self
                    .roots
                    .iter()
                    .zip(&final_offer.roots)
                    .all(|(before, after)| {
                        before.name == after.name
                            && before.entries.len() == after.entries.len()
                            && before
                                .entries
                                .iter()
                                .zip(&after.entries)
                                .all(|(left, right)| {
                                    left.relative == right.relative
                                        && left.modified == right.modified
                                        && match (&left.kind, &right.kind) {
                                            (Kind::Directory, Kind::Directory) => true,
                                            (
                                                Kind::File { bytes: left, .. },
                                                Kind::File { bytes: right, .. },
                                            ) => left == right,
                                            _ => false,
                                        }
                                })
                    }),
            "The prepared transfer differs from the approved offer"
        );
        Ok(())
    }

    fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.roots.iter().flat_map(|root| root.entries.iter())
    }

    // Both copy loops visit entries in manifest order. Walk the names once,
    // skipping directories and formatting paths only for visible samples.
    pub(crate) fn progress_files(&self) -> impl FnMut((usize, u64)) -> Option<FileProgress> + '_ {
        let count = self
            .entries()
            .filter(|entry| matches!(entry.kind, Kind::File { .. }))
            .count();
        let mut files = self
            .roots
            .iter()
            .enumerate()
            .flat_map(|(root, item)| item.entries.iter().map(move |entry| (root, entry)))
            .enumerate()
            .filter_map(|(index, (root, entry))| match entry.kind {
                Kind::Directory => None,
                Kind::File { bytes, .. } => Some((index, root, entry, bytes)),
            })
            .enumerate()
            .peekable();
        move |(index, done)| {
            while files.next_if(|(_, (i, ..))| *i < index).is_some() {}
            let &(n, (i, root, entry, total)) = files.peek()?;
            (i == index).then(|| FileProgress {
                root,
                path: wire_path(&self.roots[root].name, &entry.relative),
                number: n + 1,
                count,
                done,
                total,
            })
        }
    }

    fn id(&self) -> Result<String> {
        #[derive(Serialize)]
        struct Identity<'a> {
            roots: &'a [Root],
            skipped: &'a [String],
            #[serde(skip_serializing_if = "Option::is_none")]
            stream_id: Option<&'a str>,
        }
        // The checkpoint plan can vary between peers. Keep the existing
        // staging key so previously verified files are still reusable.
        let encoded = serde_json::to_vec(&Identity {
            roots: &self.roots,
            skipped: &self.skipped,
            stream_id: self.stream_id.as_deref(),
        })?;
        Ok(hex_digest(digest::digest(&digest::SHA256, &encoded)))
    }
}

pub(crate) fn describe(manifest: &Manifest) -> Result<u64> {
    ensure!(!manifest.roots.is_empty(), "Empty transfer");
    ensure!(
        manifest.source_folders.is_empty()
            || (manifest.source_folders.len() == manifest.roots.len()
                && manifest
                    .source_folders
                    .iter()
                    .all(|path| path.len() <= MAX_FOLDER_LABEL)),
        "Invalid source folder labels"
    );
    ensure!(
        manifest.entries().count() + manifest.skipped.len() <= MAX_ENTRIES,
        "Too many items"
    );
    if let Some(id) = &manifest.stream_id {
        ensure!(
            is_digest(id) && manifest.checkpoints.is_empty(),
            "Invalid streaming manifest"
        );
    }
    let mut total = 0_u64;
    let mut index = 0;
    let mut checkpoint_budget = resume::MAX_CHECKPOINTS;
    for root in &manifest.roots {
        validate_component(&root.name)?;
        ensure!(
            root.entries
                .first()
                .is_some_and(|entry| entry.relative.is_empty()),
            "Missing root item"
        );
        let mut parents = HashMap::new();
        for entry in &root.entries {
            ensure!(
                entry.relative.len() <= MAX_DEPTH,
                "Path is nested too deeply"
            );
            ensure!(
                entry.modified.nanoseconds < 1_000_000_000,
                "Invalid timestamp"
            );
            if let Some((component, parent)) = entry.relative.split_last() {
                validate_component(component)?;
                ensure!(
                    parents.get(parent) == Some(&true),
                    "Missing parent directory"
                );
            }
            ensure!(
                parents
                    .insert(
                        entry.relative.as_slice(),
                        matches!(entry.kind, Kind::Directory)
                    )
                    .is_none(),
                "Duplicate path in transfer"
            );
            if let Kind::File { bytes, sha256 } = &entry.kind {
                ensure!(
                    if manifest.is_streaming() {
                        sha256.is_empty()
                    } else {
                        is_digest(sha256)
                    },
                    "Invalid file hash"
                );
                total = total
                    .checked_add(*bytes)
                    .context("Transfer size overflow")?;
            }
            if let Some(checkpoints) = manifest.checkpoints.get(&index) {
                let Kind::File { bytes, .. } = &entry.kind else {
                    bail!("Transfer checkpoints refer to a folder");
                };
                checkpoints.validate(*bytes, &mut checkpoint_budget)?;
            }
            index += 1;
        }
    }
    ensure!(
        manifest
            .checkpoints
            .last_key_value()
            .is_none_or(|(&last, _)| last < index),
        "Transfer checkpoints refer to an unknown file"
    );
    Ok(total)
}

pub(crate) struct ResumeVerification<F> {
    pub parallel: bool,
    pub checked: F,
}

#[cfg(test)]
impl ResumeVerification<fn(u64, u64)> {
    pub(crate) fn silent(parallel: bool) -> Self {
        Self {
            parallel,
            checked: |_, _| {},
        }
    }
}

pub(crate) fn send(
    stream: &mut impl ReadWrite,
    prepared: &Prepared,
    mut resume: ResumeVerification<impl FnMut(u64, u64) + Send>,
    mut progress: impl FnMut(CopyProgress),
) -> Result<()> {
    let total = describe(&prepared.manifest)?;
    let reuse = delta::send(stream, prepared, &mut resume)?;
    if prepared.manifest.is_streaming() {
        return streaming::send(stream, prepared, &reuse, resume, progress);
    }
    let entries: Vec<_> = prepared.manifest.entries().collect();
    let first = read_prepared(stream)?;
    let with_checkpoints = first == resume::REQUESTS_WITH_CHECKPOINTS;
    let count = if with_checkpoints {
        ensure!(
            !prepared.manifest.checkpoints.is_empty(),
            "Unexpected checkpoint request"
        );
        read_integer(stream)?
    } else {
        first
    };
    ensure!(count <= entries.len(), "Invalid requested file count");
    let mut requests = Vec::with_capacity(count);
    let mut requested_bytes = 0_u64;
    for _ in 0..count {
        let index = read_integer(stream)?;
        ensure!(
            requests.last().is_none_or(|(last, _, _)| *last < index),
            "Invalid file order"
        );
        let Some(Entry {
            kind: Kind::File { bytes, .. },
            ..
        }) = entries.get(index)
        else {
            bail!("Receiver requested an unknown file");
        };
        let checkpoint = if with_checkpoints {
            read_integer(stream)?
        } else {
            0
        };
        let offset = if checkpoint == 0 {
            0
        } else {
            prepared
                .manifest
                .checkpoints
                .get(&index)
                .context("Receiver requested an unknown checkpoint")?
                .offset(checkpoint)?
        };
        requested_bytes += bytes - offset;
        requests.push((index, checkpoint, offset));
    }
    let mut copy = CopyProgress::start(total - requested_bytes, total, &mut progress);
    let mut output = payload::Sender::new(
        stream,
        vec![0; CHUNK],
        prepared.manifest.deflate_1m,
        prepared.usb3_speed,
    );
    for (index, checkpoint, offset) in requests {
        let entry = entries[index];
        let Kind::File { bytes, sha256 } = &entry.kind else {
            unreachable!("Requested file type was checked");
        };
        let item = prepared.sources[index]
            .as_ref()
            .context("Missing source file")?;
        let mut source = item.open()?;
        let mut hasher = if checkpoint != 0 {
            source.seek(SeekFrom::Start(offset))?;
            item.checkpoint_states
                .get(checkpoint - 1)
                .cloned()
                .context("Missing source checkpoint")?
        } else {
            digest::Context::new(&digest::SHA256)
        };
        output.file(
            &mut source,
            *bytes - offset,
            false,
            reuse.get(&index).map(|b| (b, offset)),
            &mut hasher,
            copy.copying(index, offset, &mut progress),
        )?;
        item.verify_path()?;
        ensure!(
            hex_digest(hasher.finish()) == *sha256,
            "Source changed while sending {}",
            display_path(&item.path)
        );
    }
    output.wire.flush()?;
    drop(output);
    ensure!(
        read_prepared(stream)? == PUBLISHED,
        "Missing publication confirmation"
    );
    Ok(())
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn hex_digest(digest: digest::Digest) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = digest.as_ref();
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(HEX[usize::from(byte >> 4)] as char);
        encoded.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    encoded
}

fn copy_exact(
    source: &mut impl Read,
    destination: &mut impl Write,
    bytes: u64,
    buffer: &mut [u8],
    copied: impl FnMut(u64) -> Result<()>,
) -> Result<String> {
    let mut hasher = digest::Context::new(&digest::SHA256);
    copy_hashed(source, destination, bytes, buffer, &mut hasher, copied)?;
    Ok(hex_digest(hasher.finish()))
}

fn copy_hashed(
    source: &mut impl Read,
    destination: &mut impl Write,
    mut bytes: u64,
    buffer: &mut [u8],
    hasher: &mut digest::Context,
    mut copied: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    while bytes > 0 {
        let count = bytes.min(buffer.len() as u64) as usize;
        let chunk = &mut buffer[..count];
        source.read_exact(chunk)?;
        hasher.update(chunk);
        destination.write_all(chunk)?;
        bytes -= count as u64;
        copied(count as u64)?;
    }
    Ok(())
}

fn matches_file(
    path: &Path,
    bytes: u64,
    sha256: &str,
    buffer: &mut [u8],
    mut tick: impl FnMut() -> Result<()>,
) -> Result<Option<File>> {
    if !path_exists(path)? {
        return Ok(None);
    }
    let mut file = open_regular(path)?;
    let before = FileStamp::of(&file.metadata()?);
    if before.bytes != bytes {
        return Ok(None);
    }
    let actual_digest = copy_exact(&mut file, &mut io::sink(), bytes, buffer, |_| tick())?;
    ensure!(
        before == FileStamp::of(&file.metadata()?),
        "Saved file changed during verification: {}",
        display_path(path)
    );
    Ok((actual_digest == sha256).then_some(file))
}

fn preparing_pulse(
    stream: &mut impl Write,
    next_pulse: &mut Instant,
    cancelled: &AtomicBool,
) -> Result<()> {
    ensure!(!cancelled.load(Ordering::Relaxed), "Download canceled");
    preparation_pulse(stream, next_pulse)
}

fn preparation_pulse(stream: &mut impl Write, next_pulse: &mut Instant) -> Result<()> {
    if Instant::now() >= *next_pulse {
        write_integer(stream, PREPARING)?;
        stream.flush()?;
        *next_pulse = Instant::now() + Duration::from_secs(1);
    }
    Ok(())
}

fn read_prepared(stream: &mut impl Read) -> Result<usize> {
    loop {
        let value = read_integer(stream)?;
        if value != PREPARING {
            return Ok(value);
        }
    }
}

fn read_integer(stream: &mut impl Read) -> Result<usize> {
    Ok(u32::from_be_bytes(read_array(stream)?) as usize)
}

fn write_integer(stream: &mut impl Write, number: usize) -> Result<()> {
    stream.write_all(&u32::try_from(number)?.to_be_bytes())?;
    Ok(())
}

fn path_exists(path: &Path) -> io::Result<bool> {
    Ok(metadata_if_present(path)?.is_some())
}

fn metadata_if_present(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn directory_exists(path: &Path) -> Result<bool> {
    if path_exists(path)? {
        require_directory(path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn require_directory(path: &Path) -> Result<()> {
    ensure!(
        is_directory(&fs::symlink_metadata(path).with_context(|| display_path(path).to_string())?),
        "Expected a regular directory at {}",
        display_path(path)
    );
    Ok(())
}

fn open_regular(path: &Path) -> Result<File> {
    ensure!(
        is_regular(&fs::symlink_metadata(path)?),
        "Expected a regular file at {}",
        display_path(path)
    );
    let mut options = OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    let file = options.open(path)?;
    ensure!(
        is_regular(&file.metadata()?),
        "Expected a regular file at {}",
        display_path(path)
    );
    Ok(file)
}

fn is_regular(metadata: &Metadata) -> bool {
    metadata.is_file() && !is_link(metadata)
}

fn is_directory(metadata: &Metadata) -> bool {
    metadata.is_dir() && !is_link(metadata)
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let directory = File::open(path)?;
        directory
            .sync_all()
            .with_context(|| format!("Cannot flush {}", display_path(path)))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    #[cfg(target_os = "macos")]
    let status = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    let status = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let from: Vec<_> = from.as_os_str().encode_wide().chain([0]).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain([0]).collect();
    let status = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if status != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn rename_noreplace(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Atomic publication is unavailable on this platform",
    ))
}

#[cfg(test)]
mod tests;
