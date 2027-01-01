use super::journal::{initialize_stage, stage_item, write_state};
use super::publication::publish_group;
use super::receiver::staging_base;
use super::*;
use std::io::Cursor;

mod integrity;
mod recovery;
mod selection;

fn prepare(paths: &[PathBuf]) -> Result<Prepared> {
    super::prepare(paths, &AtomicBool::new(false))
}

#[test]
fn file_changed_after_its_preview_is_rejected() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("archive.bin");
    fs::write(&path, b"before")?;
    let result = prepare_with_preview(
        std::slice::from_ref(&path),
        &AtomicBool::new(false),
        |preview| {
            assert_eq!(preview.display_names()?, ["archive.bin"]);
            assert_eq!(preview.bytes, 6);
            fs::write(&path, b"changed afterwards")?;
            Ok(())
        },
    );
    let Err(error) = result else {
        bail!("Prepared a file that changed after its offer")
    };
    let error = format!("{error:#}");
    assert!(error.contains("File changed while preparing"), "{error}");
    Ok(())
}

#[cfg(unix)]
fn replace_with_same_metadata(path: &Path) -> Result<()> {
    let before = path.metadata()?;
    let replacement = path.with_extension("new");
    fs::write(&replacement, b"second")?;
    File::open(&replacement)?.set_modified(before.modified()?)?;
    fs::rename(replacement, path)?;
    let after = path.metadata()?;
    assert_eq!(before.len(), after.len());
    assert_eq!(Modified::from(&before), Modified::from(&after));
    assert_ne!(FileIdentity::from(&before), FileIdentity::from(&after));
    Ok(())
}

#[cfg(unix)]
#[test]
fn prehash_rejects_replacement_before_or_during_hashing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("notes.txt");
    let cancel = AtomicBool::new(false);
    for during in [false, true] {
        fs::write(&path, b"before")?;
        let mut batch = scan_batch(std::slice::from_ref(&path), &cancel, |_, _| {})?;
        if !during {
            replace_with_same_metadata(&path)?;
        }
        let result = batch.finish_hashes(&cancel, |done, _| {
            if during && done > 0 {
                replace_with_same_metadata(&path).unwrap();
            }
        });
        assert!(
            result.is_err(),
            "Accepted a replaced file (during hash: {during})"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn prehashed_send_rejects_replacement_before_writing_any_payload() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("notes.txt");
    fs::write(&path, b"before")?;
    let batch = prepare(std::slice::from_ref(&path))?;
    replace_with_same_metadata(&path)?;
    let mut request = Vec::new();
    write_integer(&mut request, 1)?;
    write_integer(&mut request, 0)?;
    let mut wire = Exchange::new(&request);
    let result = send(&mut wire, &batch, ResumeVerification::silent(false), |_| {});
    assert!(result.is_err());
    assert!(wire.outgoing.is_empty(), "Wrote a replacement to the wire");
    Ok(())
}

fn receive(
    stream: &mut impl ReadWrite,
    manifest: &Manifest,
    to: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<Summary> {
    super::receive(
        stream,
        manifest,
        &Destination::open(to)?,
        &AtomicBool::new(false),
        ResumeVerification::silent(false),
        |sample| progress(sample.done, sample.total),
    )
}

fn confirm_receipt(to: &Path, manifest: &Manifest) -> Result<()> {
    super::confirm_receipt(&Destination::open(to)?, manifest)
}

#[derive(Default)]
struct Exchange {
    incoming: Cursor<Vec<u8>>,
    outgoing: Vec<u8>,
}

impl Exchange {
    fn new(incoming: &[u8]) -> Self {
        Self {
            incoming: Cursor::new(incoming.to_vec()),
            outgoing: Vec::new(),
        }
    }

    fn requests(&self) -> Vec<u32> {
        self.outgoing
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&chunk| u32::from_be_bytes(chunk))
            .filter(|index| *index != u32::MAX)
            .collect()
    }
}

impl Read for Exchange {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.incoming.read(buffer)
    }
}

impl Write for Exchange {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.outgoing.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn reuse_rejects_invalid_requests_masks_and_duplicate_claims() -> Result<()> {
    let root = tempfile::tempdir()?;
    let src = root.path().join("video.mp4");
    File::create(&src)?.set_len(2 * CHUNK as u64)?;
    let paths = std::slice::from_ref(&src);
    let mut batch = scan_batch(paths, &AtomicBool::new(false), |_, _| {})?;
    batch.enable_streaming(paths)?;
    let id = batch.manifest.id()?;
    batch.manifest.reuse_1m = true;
    assert_eq!(id, batch.manifest.id()?);
    for (words, message) in [
        (vec![2], "comparison count"),
        (vec![1, 1], "Unknown file"),
        (vec![1, 0, 0], "comparison length"),
        (vec![1, 0, 3], "comparison length"),
        (vec![1, 0, 2, 1], "comparison reply"),
        (vec![1, 0, 2, 2, 0, 4], "match bits"),
        (vec![1, 0, 2, 2, 0, 1, 1, 0], "Unverified duplicate"),
        (vec![1, 0, 2, 2, 0, 3, 1, 1], "Unexpected duplicate"),
    ] {
        let mut incoming = Vec::new();
        for n in words {
            write_integer(&mut incoming, n)?;
        }
        let mut wire = Exchange::new(&incoming);
        let err = send(&mut wire, &batch, ResumeVerification::silent(true), |_| {}).unwrap_err();
        assert!(err.to_string().contains(message), "{err:#}");
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn matching_block_hashes_cannot_replace_whole_file_verification() -> Result<()> {
    let from = tempfile::tempdir()?;
    let to = tempfile::tempdir()?;
    let original = vec![42; CHUNK];
    let src = from.path().join("clip.mp4");
    let dst = to.path().join("clip.mp4");
    fs::write(&src, &original)?;
    fs::write(&dst, &original)?;
    let mut batch = prepare(&[src])?;
    batch.manifest.reuse_1m = true;
    let mut data = Vec::new();
    write_integer(&mut data, 1)?;
    data.extend_from_slice(digest::digest(&digest::SHA256, &original).as_ref());
    data.extend_from_slice(&[0; 32]);
    let mut wire = Exchange::new(&data);
    let err = receive(&mut wire, &batch.manifest, to.path(), |_, _| {}).unwrap_err();
    assert!(
        err.to_string().contains("Full checksum mismatch"),
        "{err:#}"
    );
    assert!(fs::read(&dst)? == original);
    assert!(!to.path().join("clip (2).mp4").exists());
    assert!(confirm_receipt(to.path(), &batch.manifest).is_err());
    // Retrying with the correct checksum must reuse the original and
    // survive a second retry after a lost publication acknowledgement.
    data.truncate(data.len() - 32);
    data.extend_from_slice(digest::digest(&digest::SHA256, &original).as_ref());
    let mut wire = Exchange::new(&data);
    let summary = receive(&mut wire, &batch.manifest, to.path(), |_, _| {})?;
    assert_eq!(summary.reused_bytes, CHUNK as u64);
    let mut retry = Exchange::default();
    receive(&mut retry, &batch.manifest, to.path(), |_, _| {})?;
    confirm_receipt(to.path(), &batch.manifest)?;
    assert!(fs::read(&dst)? == original);
    assert!(!to.path().join("clip (2).mp4").exists());
    Ok(())
}

#[test]
#[cfg(unix)]
fn corrupted_payload_mixed_with_local_blocks_is_not_published() -> Result<()> {
    let from = tempfile::tempdir()?;
    let to = tempfile::tempdir()?;
    let src = from.path().join("movie.mov");
    let dst = to.path().join("movie.mov");
    let mut data = vec![42; CHUNK + 4];
    fs::write(&src, &data)?;
    data[CHUNK..].copy_from_slice(b"prev");
    fs::write(&dst, &data)?;
    let mut batch = prepare(&[src])?;
    batch.manifest.reuse_1m = true;
    let mut incoming = Vec::new();
    write_integer(&mut incoming, 2)?;
    for part in [
        &data[..CHUNK],
        &[42; 4],
        &fs::read(from.path().join("movie.mov"))?,
    ] {
        incoming.extend_from_slice(digest::digest(&digest::SHA256, part).as_ref());
    }
    incoming.extend_from_slice(b"oops");
    let mut wire = Exchange::new(&incoming);
    let err = receive(&mut wire, &batch.manifest, to.path(), |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("Checksum mismatch"), "{err:#}");
    assert!(fs::read(dst)? == data);
    assert!(!to.path().join("movie (2).mov").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_hard_link_in_staging_cannot_truncate_an_existing_file() -> Result<()> {
    let root = tempfile::tempdir()?;
    let original = root.path().join("archive");
    fs::write(&original, b"unchanged")?;
    let partial = resume::path(root.path(), 0);
    fs::hard_link(&original, &partial)?;
    assert!(resume::open(&partial).is_err());
    assert_eq!(fs::read(original)?, b"unchanged");
    Ok(())
}

#[test]
fn retries_only_unfinished_file_and_keeps_existing_folder() -> Result<()> {
    let source = tempfile::tempdir()?;
    let folder = source.path().join("Photos");
    fs::create_dir(&folder)?;
    fs::write(folder.join("a.txt"), "first")?;
    fs::write(folder.join("b.txt"), "second")?;
    fs::create_dir(folder.join("empty"))?;
    let prepared = prepare(&[folder])?;
    let to = tempfile::tempdir()?;
    let existing = to.path().join("Photos");
    fs::create_dir(&existing)?;
    fs::write(existing.join("keep.txt"), "existing")?;

    let mut interrupted = Exchange::new(b"firstsec");
    assert!(receive(&mut interrupted, &prepared.manifest, to.path(), |_, _| {}).is_err());
    assert_eq!(interrupted.requests(), [2, 1, 2]);
    assert!(!to.path().join("Photos (2)").exists());
    let saved = pending(to.path())?.pop().unwrap();
    let stage = to.path().join(STAGING_DIRECTORY).join(saved.id);
    fs::write(stage.join(".partial-interrupted"), b"unverified bytes")?;
    fs::write(stage.join(".state-interrupted"), b"unfinished journal")?;
    assert_eq!(pending(to.path())?[0].bytes, 5);

    let mut retry = Exchange::new(b"second");
    let mut progress = Vec::new();
    let summary = receive(&mut retry, &prepared.manifest, to.path(), |done, _| {
        progress.push(done);
    })?;
    assert_eq!(retry.requests(), [1, 2, PUBLISHED as u32]);
    assert_eq!(progress, [5, 11]);
    assert_eq!(summary.renamed, ["Photos -> Photos (2)"]);
    assert_eq!(fs::read(existing.join("keep.txt"))?, b"existing");
    let published = to.path().join("Photos (2)");
    assert_eq!(fs::read(published.join("a.txt"))?, b"first");
    assert_eq!(fs::read(published.join("b.txt"))?, b"second");
    assert!(published.join("empty").is_dir());
    assert_eq!(pending(to.path())?[0].bytes, 0);

    let mut lost_receipt = Exchange::default();
    let replayed_summary = receive(&mut lost_receipt, &prepared.manifest, to.path(), |_, _| {})?;
    assert_eq!(lost_receipt.requests(), [0, PUBLISHED as u32]);
    assert_eq!(replayed_summary.renamed, summary.renamed);
    assert!(!to.path().join("Photos (3)").exists());

    confirm_receipt(to.path(), &prepared.manifest)?;
    assert!(pending(to.path())?.is_empty());
    Ok(())
}

#[test]
fn resumed_publication_preserves_already_published_item() -> Result<()> {
    let source = tempfile::tempdir()?;
    let first = source.path().join("a.txt");
    let second = source.path().join("b.txt");
    fs::write(&first, "a")?;
    fs::write(&second, "b")?;
    let prepared = prepare(&[first, second])?;
    let to = tempfile::tempdir()?;
    let (directory, base) = staging_base(to.path(), true)?;
    let stage = base.join(prepared.manifest.id()?);
    let mut state = initialize_stage(&base, &stage, &prepared.manifest, || Ok(()))?;
    fs::write(stage_item(&stage, 0), "a")?;
    state.published = vec![Some("a.txt".into()), Some("b.txt".into())];
    write_state(&stage, &state)?;
    let mut staging = staging_batch::Batch::new(&stage, &prepared.manifest);
    staging.record(0, &open_regular(&stage_item(&stage, 0))?, true)?;
    let interrupted = publish_group(
        &directory,
        &mut staging,
        &mut state,
        &prepared.manifest.roots,
        &[0, 1],
        || {
            ensure!(!directory.join("a.txt").exists(), "Download canceled");
            Ok(())
        },
    );
    assert_eq!(interrupted.unwrap_err().to_string(), "Download canceled");
    assert!(stage_item(&stage, 1).exists());

    fs::write(directory.join("b.txt"), "existing")?;
    let mut exchange = Exchange::new(b"b");
    receive(&mut exchange, &prepared.manifest, to.path(), |_, _| {})?;
    assert_eq!(exchange.requests(), [1, 1, PUBLISHED as u32]);
    assert_eq!(fs::read(to.path().join("a.txt"))?, b"a");
    assert_eq!(fs::read(to.path().join("b.txt"))?, b"existing");
    assert_eq!(fs::read(to.path().join("b (2).txt"))?, b"b");
    assert!(!to.path().join("a (2).txt").exists());
    confirm_receipt(to.path(), &prepared.manifest)?;
    Ok(())
}

#[test]
fn updates_the_journal_if_a_planned_name_is_taken() -> Result<()> {
    let source = tempfile::tempdir()?;
    let file = source.path().join("file.txt");
    fs::write(&file, "received")?;
    let prepared = prepare(&[file])?;
    let to = tempfile::tempdir()?;
    let (directory, base) = staging_base(to.path(), true)?;
    let stage = base.join(prepared.manifest.id()?);
    let mut state = initialize_stage(&base, &stage, &prepared.manifest, || Ok(()))?;
    fs::write(stage_item(&stage, 0), "received")?;
    state.published[0] = Some("file.txt".into());
    write_state(&stage, &state)?;
    fs::write(directory.join("file.txt"), "existing")?;

    let mut staging = staging_batch::Batch::new(&stage, &prepared.manifest);
    staging.record(0, &open_regular(&stage_item(&stage, 0))?, true)?;
    publish_group(
        &directory,
        &mut staging,
        &mut state,
        &prepared.manifest.roots,
        &[0],
        || Ok(()),
    )?;
    assert_eq!(fs::read(directory.join("file.txt"))?, b"existing");
    assert_eq!(fs::read(directory.join("file (2).txt"))?, b"received");

    let mut retry = Exchange::default();
    let summary = receive(&mut retry, &prepared.manifest, to.path(), |_, _| {})?;
    assert_eq!(retry.requests(), [0, PUBLISHED as u32]);
    assert_eq!(summary.renamed, ["file.txt -> file (2).txt"]);
    assert!(!directory.join("file (3).txt").exists());
    confirm_receipt(to.path(), &prepared.manifest)
}

#[test]
fn publishes_top_level_files_with_matching_names() -> Result<()> {
    let source = tempfile::tempdir()?;
    let mut files = Vec::new();
    for (index, name) in ["photo.jpg", "photo.jpg", "Photo.jpg"]
        .into_iter()
        .enumerate()
    {
        let folder = source.path().join(index.to_string());
        fs::create_dir(&folder)?;
        let file = folder.join(name);
        fs::write(&file, [b'1' + index as u8])?;
        files.push(file);
    }
    let prepared = prepare(&files)?;
    let to = tempfile::tempdir()?;
    fs::write(to.path().join("photo.jpg"), b"existing")?;
    let case_insensitive = to.path().join("Photo.jpg").exists();
    let mut exchange = Exchange::new(b"123");
    receive(&mut exchange, &prepared.manifest, to.path(), |_, _| {})?;
    let third = if case_insensitive {
        "Photo (4).jpg"
    } else {
        "Photo.jpg"
    };
    assert_eq!(fs::read(to.path().join("photo.jpg"))?, b"existing");
    assert_eq!(fs::read(to.path().join("photo (2).jpg"))?, b"1");
    assert_eq!(fs::read(to.path().join("photo (3).jpg"))?, b"2");
    assert_eq!(fs::read(to.path().join(third))?, b"3");
    confirm_receipt(to.path(), &prepared.manifest)
}

#[test]
fn reuses_completed_small_files_left_before_group_sync() -> Result<()> {
    let source = tempfile::tempdir()?;
    let folder = source.path().join("batch");
    fs::create_dir(&folder)?;
    fs::write(folder.join("a.txt"), b"first")?;
    fs::write(folder.join("b.txt"), b"second")?;
    let prepared = prepare(&[folder])?;
    let to = tempfile::tempdir()?;
    let (_, base) = staging_base(to.path(), true)?;
    let stage = base.join(prepared.manifest.id()?);
    initialize_stage(&base, &stage, &prepared.manifest, || Ok(()))?;
    fs::write(resume::path(&stage, 1), b"first")?;
    fs::write(resume::path(&stage, 2), b"wrong!")?;

    let mut exchange = Exchange::new(b"second");
    let mut initial = None;
    receive(&mut exchange, &prepared.manifest, to.path(), |done, _| {
        initial.get_or_insert(done);
    })?;
    assert_eq!(initial, Some(5));
    assert_eq!(exchange.requests(), [1, 2, PUBLISHED as u32]);
    assert_eq!(fs::read(to.path().join("batch/a.txt"))?, b"first");
    assert_eq!(fs::read(to.path().join("batch/b.txt"))?, b"second");
    confirm_receipt(to.path(), &prepared.manifest)
}

#[test]
fn interrupted_small_file_groups_recheck_completed_files_on_retry() -> Result<()> {
    let source = tempfile::tempdir()?;
    let folder = source.path().join("batch");
    fs::create_dir(&folder)?;
    let mut bytes = Vec::new();
    for i in 0..70u16 {
        fs::write(folder.join(format!("file-{i:03}")), i.to_be_bytes())?;
        bytes.extend(i.to_be_bytes());
    }
    let prepared = prepare(&[folder])?;
    let to = tempfile::tempdir()?;
    let manifest = &prepared.manifest;
    // One full group, two verified files and half of the next file.
    let mut interrupted = Exchange::new(&bytes[..133]);
    assert!(receive(&mut interrupted, manifest, to.path(), |_, _| {}).is_err());
    let saved = pending(to.path())?.pop().unwrap();
    assert_eq!(saved.bytes, 132);
    assert!(!to.path().join("batch").exists());
    let stage = to.path().join(STAGING_DIRECTORY).join(saved.id);
    fs::write(stage_item(&stage, 0).join("file-063"), b"xx")?;

    let mut retry = Exchange::new(&[&bytes[126..128], &bytes[132..]].concat());
    receive(&mut retry, manifest, to.path(), |_, _| {})?;
    // Entry zero is the directory. Only the damaged and unfinished files
    // should have been requested again.
    assert_eq!(retry.requests(), [5, 64, 67, 68, 69, 70, PUBLISHED as u32]);
    for i in 0..70u16 {
        assert_eq!(
            fs::read(to.path().join(format!("batch/file-{i:03}")))?,
            i.to_be_bytes()
        );
    }
    confirm_receipt(to.path(), manifest)
}

#[test]
#[cfg(unix)]
fn a_replacement_cannot_inherit_a_verified_resume_prefix() -> Result<()> {
    let root = tempfile::tempdir()?;
    let partial = root.path().join("partial");
    fs::write(&partial, b"valid")?;
    let checkpoints = Checkpoints {
        interval: 5,
        digests: vec![hex_digest(digest::digest(&digest::SHA256, b"valid"))],
    };
    let prefix = checkpoints
        .verify_saved(&partial, &mut [0; 5], || Ok(()))?
        .unwrap();
    let modified = fs::metadata(&partial)?.modified()?;
    fs::rename(&partial, root.path().join("old"))?;
    fs::write(&partial, b"other")?;
    File::open(&partial)?.set_modified(modified)?;
    assert!(prefix.require_unchanged(&fs::metadata(&partial)?).is_err());
    Ok(())
}

#[test]
fn rejects_a_corrupt_checkpoint_and_reuses_the_valid_prefix() -> Result<()> {
    let source = tempfile::tempdir()?;
    let original = source.path().join("large.bin");
    let interval = 16 * 1024 * 1024;
    let bytes = 2 * interval + 2;
    File::create(&original)?.set_len(bytes)?;
    let prepared = prepare(&[original])?;
    let to = tempfile::tempdir()?;
    let (_, base) = staging_base(to.path(), true)?;
    let stage = base.join(prepared.manifest.id()?);
    initialize_stage(&base, &stage, &prepared.manifest, || Ok(()))?;
    let mut partial = resume::open(&resume::path(&stage, 0))?;
    partial.set_len(2 * interval + 1)?;
    partial.seek(SeekFrom::Start(interval))?;
    partial.write_all(b"changed bytes")?;
    drop(partial);

    let mut remaining = Exchange::new(&vec![0; (bytes - interval) as usize]);
    let mut initial = None;
    receive(&mut remaining, &prepared.manifest, to.path(), |done, _| {
        initial.get_or_insert(done);
    })?;
    assert_eq!(initial, Some(interval));
    assert_eq!(
        remaining.requests(),
        [
            resume::REQUESTS_WITH_CHECKPOINTS as u32,
            1,
            0,
            1,
            PUBLISHED as u32
        ]
    );
    let saved = to.path().join("large.bin");
    assert_eq!(fs::metadata(&saved)?.len(), bytes);
    let mut file = File::open(&saved)?;
    file.seek(SeekFrom::Start(interval))?;
    let mut recovered = [0xff; 13];
    file.read_exact(&mut recovered)?;
    assert_eq!(recovered, [0; 13]);
    confirm_receipt(to.path(), &prepared.manifest)
}

#[test]
fn malformed_request_and_traversal_paths_are_rejected() -> Result<()> {
    let files = tempfile::tempdir()?;
    let file = files.path().join("file.txt");
    fs::write(&file, "contents")?;
    let mut prepared = prepare(&[file])?;
    let mut transfer = Exchange::new(&[0, 0, 0, 1, 0, 0, 0, 32]);
    assert!(
        send(
            &mut transfer,
            &prepared,
            ResumeVerification::silent(false),
            |_| {}
        )
        .is_err()
    );
    assert!(transfer.outgoing.is_empty());
    prepared.manifest.roots[0].name = "..".to_string();
    assert!(describe(&prepared.manifest).is_err());
    Ok(())
}

#[test]
fn preserves_unicode_and_handles_destination_case_collisions() -> Result<()> {
    let source = tempfile::tempdir()?;
    let folder = source.path().join("album");
    fs::create_dir(&folder)?;
    fs::write(folder.join("first"), "top")?;
    fs::write(folder.join("second"), "bottom")?;
    let mut prepared = prepare(&[folder])?;
    prepared.manifest.roots[0].entries[1].relative = vec!["Photo-猫.jpg".into()];
    prepared.manifest.roots[0].entries[2].relative = vec!["photo-猫.jpg".into()];

    let to = tempfile::tempdir()?;
    fs::write(to.path().join("CaseProbe"), b"")?;
    let case_insensitive = to.path().join("caseprobe").exists();
    let mut exchange = Exchange::new(b"topbottom");
    let summary = receive(&mut exchange, &prepared.manifest, to.path(), |_, _| {})?;
    let published = to.path().join("album");
    let second = if case_insensitive {
        assert_eq!(
            summary.renamed,
            ["album/photo-猫.jpg -> album/photo-猫 (2).jpg"]
        );
        "photo-猫 (2).jpg"
    } else {
        assert!(summary.renamed.is_empty());
        "photo-猫.jpg"
    };
    assert_eq!(fs::read(published.join("Photo-猫.jpg"))?, b"top");
    assert_eq!(fs::read(published.join(second))?, b"bottom");
    confirm_receipt(to.path(), &prepared.manifest)?;
    Ok(())
}

#[test]
fn streamed_files_check_their_hash_before_publication() -> Result<()> {
    let source = tempfile::tempdir()?;
    let file = source.path().join("example.txt");
    fs::write(&file, b"payload")?;
    let paths = [file];
    let mut batch = scan_batch(&paths, &AtomicBool::new(false), |_, _| {})?;
    batch.enable_streaming(&paths)?;
    let destination = tempfile::tempdir()?;

    let mut incoming = vec![0; 4];
    incoming.extend_from_slice(b"payload");
    incoming.extend_from_slice(&[0; 32]);
    let error = receive(
        &mut Exchange::new(&incoming),
        &batch.manifest,
        destination.path(),
        |_, _| {},
    )
    .unwrap_err();
    assert!(error.to_string().contains("Checksum mismatch"), "{error:#}");
    assert!(!destination.path().join("example.txt").exists());
    Ok(())
}

#[test]
fn valid_compression_does_not_replace_the_original_sha256_or_change_resume_id() -> Result<()> {
    let source = tempfile::tempdir()?;
    let path = source.path().join("data");
    fs::write(&path, [5; 8192])?;
    let mut prepared = prepare(&[path])?;
    let id = prepared.manifest.id()?;
    prepared.manifest.offer_compression();
    assert!(prepared.manifest.deflate_1m);
    assert_eq!(prepared.manifest.id()?, id);

    // The block itself is valid but its expanded content differs from the offer.
    let mut exchange = Exchange::default();
    {
        let mut sender = payload::Sender::new(&mut exchange.incoming, vec![0; CHUNK], true, None);
        sender.file(
            &mut Cursor::new([6; 8192]),
            8192,
            false,
            None,
            &mut digest::Context::new(&digest::SHA256),
            |_| Ok(()),
        )?;
        sender.wire.flush()?;
    }
    exchange.incoming.set_position(0);
    assert!(exchange.incoming.get_ref().len() < 8192);
    let to = tempfile::tempdir()?;
    let error = receive(&mut exchange, &prepared.manifest, to.path(), |_, _| {}).unwrap_err();
    assert!(error.to_string().contains("Checksum mismatch"), "{error:#}");
    assert!(!to.path().join("data").exists());
    let saved = pending(to.path())?;
    assert_eq!(saved[0].id, id);
    assert_eq!(saved[0].bytes, 0);
    Ok(())
}

#[test]
fn bad_checksum_is_not_published_and_staged_batch_can_be_discarded() -> Result<()> {
    let files = tempfile::tempdir()?;
    let file = files.path().join("file.txt");
    fs::write(&file, "content")?;
    let prepared = prepare(&[file])?;
    let to = tempfile::tempdir()?;
    let mut exchange = Exchange::new(b"corrupt");
    let error = receive(&mut exchange, &prepared.manifest, to.path(), |_, _| {})
        .expect_err("corrupted payload must fail checksum verification");
    assert!(error.to_string().contains("Checksum mismatch"));
    assert!(!to.path().join("file.txt").exists());
    let pending = pending(to.path())?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].bytes, 0);
    discard(to.path(), &pending[0].id)?;
    Ok(())
}

#[test]
fn preserves_sha256_digests_written_by_previous_versions() -> Result<()> {
    let mut input = &b"abc"[..];
    let mut buffer = [0; 2];
    let actual = copy_exact(&mut input, &mut io::sink(), 3, &mut buffer, |_| Ok(()))?;
    assert_eq!(
        actual,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    Ok(())
}

#[test]
fn storage_full_does_not_report_progress_for_unwritten_bytes() {
    struct FullDestination;

    impl Write for FullDestination {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::StorageFull.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut input = &b"data"[..];
    let mut buffer = [0; 4];
    let result = copy_exact(&mut input, &mut FullDestination, 4, &mut buffer, |_| {
        panic!("unwritten bytes must not count as transferred");
    });
    let error = result.unwrap_err().downcast::<io::Error>().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
}

#[cfg(unix)]
#[test]
fn selected_links_and_invalid_terminal_text_are_safe() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let folder = temp.path().join("collection");
    fs::create_dir(&folder)?;
    fs::write(folder.join("hello.txt"), "file")?;
    let link = folder.join("\u{1b}[test");
    std::os::unix::fs::symlink("/etc/passwd", link)?;
    let prepared = prepare(&[folder])?;
    let to = tempfile::tempdir()?;
    let mut exchange = Exchange::new(b"file");
    let summary = receive(&mut exchange, &prepared.manifest, to.path(), |_, _| {})?;
    assert_eq!(summary.skipped.len(), 1);
    assert!(summary.skipped[0].contains(r"\u{1b}"));
    assert!(!summary.skipped[0].contains('\u{1b}'));
    assert_eq!(fs::read_dir(to.path().join("collection"))?.count(), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn skipped_directory_link_stays_skipped_with_trailing_slash() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let target = temp.path().join("private");
    fs::create_dir(&target)?;
    fs::write(target.join("data.txt"), "contents")?;
    let link = temp.path().join("shortcut");
    std::os::unix::fs::symlink(target, &link)?;

    let mut trailing_slash = link.as_os_str().to_os_string();
    trailing_slash.push("/");
    for path in [PathBuf::from(trailing_slash), link.join(".")] {
        let error = prepare(&[path]).err().expect("directory link was sent");
        assert!(error.to_string().contains("shortcut (link)"));
    }
    Ok(())
}

#[test]
fn reserved_staging_folder_is_not_repurposed() -> Result<()> {
    let destination = tempfile::tempdir()?;
    let reserved = destination.path().join(STAGING_DIRECTORY);
    fs::create_dir(&reserved)?;
    fs::write(reserved.join("personal"), "keep this")?;
    assert!(staging_base(destination.path(), true).is_err());
    assert_eq!(fs::read(reserved.join("personal"))?, b"keep this");
    Ok(())
}
