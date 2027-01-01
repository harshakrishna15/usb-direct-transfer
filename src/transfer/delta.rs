//! Negotiated reuse of regular files directly under the approved destination.
//! Only sender hashes travel over TLS. The receiver returns a match bitmap,
//! never bytes or hashes from an unrelated local file. All offsets count
//! original bytes, independent of compression and resume checkpoints.
use super::{
    CHUNK, FileStamp, Kind, Manifest, Prepared, ReadWrite, ResumeVerification, hex_digest,
    is_regular, journal::State, preparation_pulse, preparing_pulse, read_array, read_integer,
    read_prepared, receiver::StagedFile, validate_local_component, write_integer,
};
use anyhow::{Context, Result, ensure};
use ring::digest;
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BLOCK: u64 = CHUNK as u64;
const WINDOW: usize = u64::BITS as usize;
// At most 1 MiB of match bits, plus one partial word per candidate. Larger
// offers continue using the ordinary stream once the budget is exhausted.
const MAX_BLOCKS: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Blocks {
    words: Vec<u64>,
    pub skip: bool,
}

impl Blocks {
    pub fn contains(&self, offset: u64) -> bool {
        let block = offset / BLOCK;
        offset.is_multiple_of(BLOCK)
            && self
                .words
                .get((block / WINDOW as u64) as usize)
                .is_some_and(|word| word & (1 << (block % WINDOW as u64)) != 0)
    }

    fn covers(&self, bytes: u64) -> bool {
        self.words
            .iter()
            .map(|word| u64::from(word.count_ones()))
            .sum::<u64>()
            == bytes.div_ceil(BLOCK)
    }
}

pub(super) type Outgoing = BTreeMap<usize, Blocks>;

// A request can select only an offered file and a bounded number of blocks
// starting at offset zero. Both sides derive every block length from the offer.
#[derive(Clone, Copy)]
struct Request {
    index: usize,
    count: usize,
    bytes: u64,
}

impl Request {
    fn checked(index: usize, count: usize, bytes: u64, budget: &mut usize) -> Result<Self> {
        ensure!(
            (count > 0 || bytes == 0) && count <= *budget && count as u64 <= bytes.div_ceil(BLOCK),
            "Invalid block comparison length"
        );
        *budget -= count;
        Ok(Self {
            index,
            count,
            bytes,
        })
    }

    fn length(self) -> u64 {
        (self.count as u64 * BLOCK).min(self.bytes)
    }
}

// Each side hashes a window in parallel with the other computer. A heartbeat
// keeps a slow drive from timing out. Each digest describes original bytes.
fn hashes(
    file: &mut File,
    bytes: u64,
    buffer: &mut [u8],
    full: &mut digest::Context,
    table: &mut Vec<u8>,
    tick: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    super::payload::pipeline(
        bytes,
        buffer,
        |data| file.read_exact(data),
        |data| Ok(digest::digest(&digest::SHA256, data)),
        |data, hash| {
            full.update(data);
            table.extend_from_slice(hash.as_ref());
            Ok(())
        },
        tick,
    )
}

pub(super) fn send(
    wire: &mut impl ReadWrite,
    batch: &Prepared,
    resume: &mut ResumeVerification<impl FnMut(u64, u64)>,
) -> Result<Outgoing> {
    let mut plan = Outgoing::new();
    if !batch.manifest.reuse_1m {
        return Ok(plan);
    }
    let count = read_prepared(wire)?;
    if count == 0 {
        return Ok(plan);
    }
    let entries: Vec<_> = batch.manifest.entries().collect();
    ensure!(count <= entries.len(), "Invalid comparison count");
    let mut requests = Vec::with_capacity(count);
    let mut budget = MAX_BLOCKS;
    for _ in 0..count {
        let index = read_integer(wire)?;
        ensure!(
            requests.last().is_none_or(|r: &Request| r.index < index),
            "Unordered block comparison"
        );
        let Some(Kind::File { bytes, .. }) = entries.get(index).map(|e| &e.kind) else {
            anyhow::bail!("Unknown file in block comparison");
        };
        requests.push(Request::checked(
            index,
            read_integer(wire)?,
            *bytes,
            &mut budget,
        )?);
    }

    let total = requests.iter().map(|r| r.length()).sum();
    let mut checked = 0;
    if total > 0 {
        (resume.checked)(0, total);
    }
    let mut buffer = vec![0; CHUNK];
    let mut pulse = Instant::now() + Duration::from_secs(1);
    // Bundle consecutive single-block sidecars. Each reply remains framed
    // independently, but a folder of subtitles needn't wait one RTT per file.
    let mut messages = Vec::with_capacity(WINDOW * (4 + 2 * 32));
    let mut pending = Vec::with_capacity(WINDOW);
    let mut requests = requests.into_iter().peekable();
    while let Some(req) = requests.next() {
        let source = batch.sources[req.index]
            .as_ref()
            .context("Missing comparison source")?;
        let mut file = source.open()?;
        let mut remaining = req.length();
        let mut full = digest::Context::new(&digest::SHA256);
        plan.insert(req.index, Blocks::default());
        // Even an empty member of a streaming folder has a whole-file hash.
        loop {
            let len = remaining.min(BLOCK * WINDOW as u64);
            let n = len.div_ceil(BLOCK) as usize;
            write_integer(&mut messages, n)?;
            hashes(&mut file, len, &mut buffer, &mut full, &mut messages, |n| {
                checked += n;
                (resume.checked)(checked, total);
                preparation_pulse(wire, &mut pulse)
            })?;
            remaining -= len;
            if remaining == 0 {
                source.verify_path()?;
                let hash = full.clone().finish();
                if let Kind::File { sha256, .. } = &entries[req.index].kind
                    && !sha256.is_empty()
                    && req.length() == req.bytes
                {
                    ensure!(
                        hex_digest(hash) == *sha256,
                        "Source changed since the offer"
                    );
                }
                messages.extend_from_slice(hash.as_ref());
            }
            pending.push((req.index, n));
            if req.count <= 1
                && pending.len() < WINDOW
                && requests.peek().is_some_and(|next| next.count <= 1)
            {
                break;
            }
            wire.write_all(&messages)?;
            wire.flush()?;
            messages.clear();
            for (index, n) in pending.drain(..) {
                ensure!(read_prepared(wire)? == n, "Invalid comparison reply");
                let mask = u64::from_be_bytes(read_array(wire)?);
                ensure!(n == WINDOW || mask >> n == 0, "Invalid block match bits");
                plan.get_mut(&index).expect("pending file").words.push(mask);
            }
            if remaining == 0 {
                break;
            }
        }
    }

    // Prehashed transfers already have an explicit list of requested files.
    // Streaming transfers must agree which complete files need no payload.
    if batch.manifest.is_streaming() {
        let skipped = read_prepared(wire)?;
        ensure!(skipped <= plan.len(), "Invalid duplicate count");
        for _ in 0..skipped {
            let index = read_integer(wire)?;
            let blocks = plan.get_mut(&index).context("Unexpected duplicate index")?;
            let Kind::File { bytes, .. } = entries[index].kind else {
                unreachable!()
            };
            ensure!(
                !blocks.skip && blocks.covers(bytes),
                "Unverified duplicate file"
            );
            blocks.skip = true;
        }
    }
    Ok(plan)
}

// Walk each component relative to an open directory. Never follow symlinks,
// even if a directory is swapped between discovery and reuse. Do not probe
// hidden names, staging data, special files, or hard links.
#[cfg(unix)]
fn open_at(base: &File, relative: &Path, directory: bool) -> Result<File> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
    use std::os::unix::fs::MetadataExt;
    let mut parent = None;
    let mut parts = relative.components().peekable();
    while let Some(component) = parts.next() {
        let std::path::Component::Normal(name) = component else {
            anyhow::bail!("Invalid comparison path")
        };
        let name = name.to_str().context("Invalid comparison path")?;
        validate_local_component(name)?;
        ensure!(!name.starts_with('.'), "Private comparison path");
        let dir = directory || parts.peek().is_some();
        let parent_fd = parent.as_ref().unwrap_or(base);
        let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        if dir {
            flags |= OFlags::DIRECTORY;
        } else {
            let stat = statat(parent_fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
            ensure!(
                FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    && stat.st_nlink == 1,
                "Invalid comparison file"
            );
        }
        let file = File::from(openat(parent_fd, name, flags, Mode::empty())?);
        if !dir {
            let meta = file.metadata()?;
            ensure!(
                is_regular(&meta) && meta.nlink() == 1,
                "Invalid comparison file"
            );
        }
        parent = Some(file);
    }
    parent.context("Invalid local comparison path")
}

#[cfg(not(unix))]
fn open_at(_: &File, _: &Path, _: bool) -> Result<File> {
    anyhow::bail!("Local comparison is unavailable on this platform")
}

pub(super) struct Basis {
    base: Arc<File>,
    relative: PathBuf,
    stamp: FileStamp,
    blocks: Blocks,
    identical: bool,
}

impl Basis {
    // Small prehashed files can be verified directly from the offer, without
    // a block request. Neither peer counts those toward payload synchronization.
    pub fn local_only(&self) -> bool {
        self.identical && self.blocks.words.is_empty()
    }

    pub fn open(&self) -> Result<File> {
        let file = open_at(&self.base, &self.relative, false)?;
        self.verify(&file)?;
        Ok(file)
    }

    fn verify(&self, file: &File) -> Result<()> {
        ensure!(
            self.stamp == FileStamp::of(&file.metadata()?),
            "Local copy changed during comparison"
        );
        Ok(())
    }

    pub fn read(&self, file: &mut File, offset: u64, data: &mut [u8]) -> io::Result<bool> {
        if !self.identical && !self.blocks.contains(offset) {
            return Ok(false);
        }
        file.seek(io::SeekFrom::Start(offset))?;
        file.read_exact(data)?;
        Ok(true)
    }
}

#[derive(Default)]
pub(super) struct Duplicates {
    pub roots: Vec<usize>,
    files: Vec<Basis>,
    directories: Vec<(Arc<File>, PathBuf, FileStamp)>,
}

// All offered names already exist, with distinct paths and verified contents.
// An earlier folder may have additional entries. In that case keep the trees
// separate. Count direct children only and stop at the first excess entry.
#[cfg(unix)]
fn complete_tree(
    dirs: &[(Arc<File>, PathBuf, FileStamp)],
    expected: usize,
    mut tick: impl FnMut() -> Result<()>,
) -> Result<bool> {
    let mut children = 0;
    for (base, path, _) in dirs {
        let dir = open_at(base, path, true)?;
        for entry in rustix::fs::Dir::read_from(&dir)? {
            tick()?;
            if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
                children += 1;
                if children > expected {
                    return Ok(false);
                }
            }
        }
    }
    Ok(children == expected)
}

impl Duplicates {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|file| file.stamp.bytes).sum()
    }

    pub fn verify(&self, mut tick: impl FnMut() -> Result<()>) -> Result<()> {
        for basis in &self.files {
            tick()?;
            basis.open()?;
        }
        for (base, path, stamp) in &self.directories {
            tick()?;
            ensure!(
                *stamp == FileStamp::of(&open_at(base, path, true)?.metadata()?),
                "Existing directory changed"
            );
        }
        Ok(())
    }
}

fn compare(
    wire: &mut impl ReadWrite,
    req: Request,
    basis: &mut Basis,
    sha256: &str,
    buffer: &mut [u8],
    mut tick: impl FnMut(u64, &mut dyn Write) -> Result<()>,
) -> Result<()> {
    let mut file = basis.open()?;
    let mut full = digest::Context::new(&digest::SHA256);
    let mut remaining = req.length();
    let mut remote = [0; WINDOW * 32];
    let mut table = Vec::with_capacity(WINDOW * 32);
    loop {
        let len = remaining.min(BLOCK * WINDOW as u64);
        table.clear();
        hashes(&mut file, len, buffer, &mut full, &mut table, |n| {
            tick(n, wire)
        })?;
        remaining -= len;
        let n = table.len() / 32;
        ensure!(read_prepared(wire)? == n, "Invalid comparison window");
        wire.read_exact(&mut remote[..table.len()])?;
        let mut mask = 0u64;
        for (i, (local, offered)) in table
            .as_chunks::<32>()
            .0
            .iter()
            .zip(remote.as_chunks::<32>().0)
            .enumerate()
        {
            if local == offered {
                mask |= 1 << i;
            }
        }
        basis.blocks.words.push(mask);
        if remaining == 0 {
            let expected = read_array::<32>(wire)?;
            basis.verify(&file)?;
            if req.bytes == basis.stamp.bytes && basis.blocks.covers(req.bytes) {
                let actual = full.clone().finish();
                ensure!(
                    actual.as_ref() == expected
                        && (sha256.is_empty() || hex_digest(actual) == sha256),
                    "Full checksum mismatch for matching blocks"
                );
                basis.identical = true;
            }
        }
        let mut response = [0; 12];
        response[..4].copy_from_slice(&(n as u32).to_be_bytes());
        response[4..].copy_from_slice(&mask.to_be_bytes());
        wire.write_all(&response)?;
        wire.flush()?;
        if remaining == 0 {
            break;
        }
    }
    Ok(())
}

// The caller constructs files in manifest order. Only consider approved
// same-name paths, and only for roots that have not already been published.
pub(super) fn receive(
    input: &mut super::payload::Receiver<impl ReadWrite>,
    directory: &Path,
    manifest: &Manifest,
    state: &State,
    files: &mut Vec<StagedFile<'_>>,
    resume: &mut ResumeVerification<impl FnMut(u64, u64)>,
) -> Result<Duplicates> {
    let mut duplicates = Duplicates::default();
    if !manifest.reuse_1m {
        return Ok(duplicates);
    }
    let wire = &mut *input.wire;
    let mut pulse = Instant::now() + Duration::from_secs(1);
    let mut budget = MAX_BLOCKS;
    let mut requests = Vec::new();
    let mut groups = Vec::new();
    let mut options = File::options();
    options.read(true);
    super::no_follow(&mut options);
    let Some(base) = cfg!(unix).then(|| options.open(directory).ok()).flatten() else {
        write_integer(wire, 0)?;
        wire.flush()?;
        return Ok(duplicates);
    };
    let base = Arc::new(base);
    let mut position = 0;
    let mut names = HashSet::new();
    for (root_index, root) in manifest.roots.iter().enumerate() {
        let start = position;
        let mut dirs = Vec::new();
        let mut all_dirs = names.insert(&root.name);
        for (entry, mapped) in root.entries.iter().zip(&state.paths[root_index]) {
            preparing_pulse(wire, &mut pulse, input.cancelled)?;
            // Case-folding or local filename restrictions may have forced
            // a rename. Do not collapse distinct files into one local path.
            all_dirs &= *mapped == entry.relative;
            let mut path = PathBuf::from(&root.name);
            path.extend(&entry.relative);
            if matches!(entry.kind, Kind::Directory) {
                if let Ok(dir) = open_at(&base, &path, true) {
                    dirs.push((base.clone(), path, FileStamp::of(&dir.metadata()?)));
                } else {
                    all_dirs = false;
                    if entry.relative.is_empty() {
                        // One failed lookup covers a whole new folder.
                        position += root
                            .entries
                            .iter()
                            .filter(|e| matches!(e.kind, Kind::File { .. }))
                            .count();
                        break;
                    }
                }
                continue;
            }
            let file = &mut files[position];
            position += 1;
            if !file.is_staged || budget == 0 {
                continue;
            }
            let Ok(mut local) = open_at(&base, &path, false) else {
                continue;
            };
            let stamp = FileStamp::of(&local.metadata()?);
            let mut basis = Basis {
                base: base.clone(),
                relative: path,
                stamp,
                blocks: Blocks::default(),
                identical: false,
            };
            // Small prehashed files already have the sender's complete
            // checksum. No extra round trip is necessary to recognize a copy.
            if file.bytes < BLOCK && !file.sha256.is_empty() {
                if stamp.bytes == file.bytes {
                    let bytes = &mut input.buffer[..file.bytes as usize];
                    local.read_exact(bytes)?;
                    basis.verify(&local)?;
                    basis.identical =
                        hex_digest(digest::digest(&digest::SHA256, bytes)) == file.sha256;
                    if basis.identical {
                        file.basis = Some(basis);
                    }
                }
                continue;
            }
            let count = if stamp.bytes >= file.bytes {
                file.bytes.div_ceil(BLOCK)
            } else {
                stamp.bytes / BLOCK
            };
            if (count == 0 && (file.bytes != 0 || stamp.bytes != 0)) || count > budget as u64 {
                continue;
            }
            let req = Request::checked(file.index, count as usize, file.bytes, &mut budget)?;
            file.basis = Some(basis);
            requests.push((position - 1, req));
        }
        if all_dirs && start != position {
            groups.push((root_index, start..position, dirs));
        }
    }
    {
        let mut writer = io::BufWriter::new(&mut *wire);
        write_integer(&mut writer, requests.len())?;
        for (_, req) in &requests {
            write_integer(&mut writer, req.index)?;
            write_integer(&mut writer, req.count)?;
        }
        writer.flush()?;
    }

    let total = requests.iter().map(|(_, r)| r.length()).sum();
    let need_reply = !requests.is_empty() && manifest.is_streaming();
    let mut checked = 0;
    if total > 0 {
        (resume.checked)(0, total);
    }
    for (i, req) in requests {
        let file = &mut files[i];
        let basis = file.basis.as_mut().context("Missing comparison basis")?;
        compare(
            wire,
            req,
            basis,
            file.sha256,
            &mut input.buffer,
            |n, mut w| {
                checked += n;
                (resume.checked)(checked, total);
                preparing_pulse(&mut w, &mut pulse, input.cancelled)
            },
        )?;
        if !basis.identical && basis.blocks.words.iter().all(|w| *w == 0) {
            file.basis = None;
        }
    }
    // A folder is reused only as a whole. For a partially matching folder,
    // build a new, separate tree using the verified matching blocks.
    let mut skipped = Vec::new();
    let mut reused_roots = HashSet::new();
    for (root, range, dirs) in groups {
        if files[range.clone()]
            .iter()
            .all(|f| f.basis.as_ref().is_some_and(|b| b.identical))
        {
            #[cfg(unix)]
            if !complete_tree(&dirs, manifest.roots[root].entries.len() - 1, || {
                preparing_pulse(wire, &mut pulse, input.cancelled)
            })? {
                continue;
            }
            // Different spellings can refer to the same file on a volume
            // that folds case or normalizes Unicode. Each selected root must
            // still have its own destination, even when all bytes match.
            let root_stamp = match dirs.first() {
                Some((_, _, stamp)) => *stamp,
                None => {
                    files[range.start]
                        .basis
                        .as_ref()
                        .context("Missing verified duplicate")?
                        .stamp
                }
            };
            if !reused_roots.insert(root_stamp.identity) {
                continue;
            }
            duplicates.roots.push(root);
            duplicates.directories.extend(dirs);
            for file in &mut files[range] {
                skipped.push(file.index);
                duplicates
                    .files
                    .push(file.basis.take().context("Missing verified duplicate")?);
            }
        }
    }
    duplicates.verify(|| preparing_pulse(wire, &mut pulse, input.cancelled))?;
    if need_reply {
        let mut writer = io::BufWriter::new(&mut *wire);
        write_integer(&mut writer, skipped.len())?;
        for &index in &skipped {
            write_integer(&mut writer, index)?;
        }
        writer.flush()?;
    }
    files.retain(|file| skipped.binary_search(&file.index).is_err());
    Ok(duplicates)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn comparison_stays_inside_the_destination_and_rechecks_identity() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dest = root.path().join("dest");
        let folder = dest.join("Videos");
        fs::create_dir_all(&folder)?;
        let base = Arc::new(File::open(&dest)?);
        let src = folder.join("clip.mp4");
        fs::write(&src, b"first")?;
        fs::write(dest.join(".private"), b"hidden")?;
        symlink(&folder, dest.join("linked"))?;
        symlink(&src, dest.join("link.mp4"))?;
        for name in [
            "../other",
            "/unexpected",
            ".private",
            "linked/clip.mp4",
            "link.mp4",
            "Videos",
        ] {
            assert!(open_at(&base, Path::new(name), false).is_err());
        }
        let relative = PathBuf::from("Videos/clip.mp4");
        let basis = Basis {
            stamp: FileStamp::of(&open_at(&base, &relative, false)?.metadata()?),
            base: base.clone(),
            relative,
            blocks: Blocks::default(),
            identical: true,
        };
        basis.open()?;
        fs::rename(&src, root.path().join("elsewhere"))?;
        fs::write(&src, b"other")?;
        assert!(basis.open().is_err());
        fs::hard_link(&src, dest.join("hardlink"))?;
        assert!(open_at(&base, &basis.relative, false).is_err());
        Ok(())
    }

    #[test]
    fn bitmap_and_request_limits_use_original_aligned_offsets() -> Result<()> {
        let mut budget = 65;
        let req = Request::checked(0, 65, 64 * BLOCK + 1, &mut budget)?;
        assert_eq!(req.length(), 64 * BLOCK + 1);
        assert!(Request::checked(1, 1, 1, &mut budget).is_err());
        let blocks = Blocks {
            words: vec![1, 1],
            skip: false,
        };
        assert!(blocks.contains(0));
        assert!(!blocks.contains(1));
        assert!(!blocks.contains(63 * BLOCK));
        assert!(blocks.contains(64 * BLOCK));
        assert!(!blocks.contains(128 * BLOCK));
        assert!(!blocks.covers(req.bytes));
        Ok(())
    }
}
