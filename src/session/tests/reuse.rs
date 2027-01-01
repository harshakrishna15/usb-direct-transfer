use super::*;
use std::os::unix::fs::{FileExt, MetadataExt};

const MIB: u64 = 1 << 20;

fn receipt(peer: &Endpoint) -> Summary {
    peer.next(|event| match event {
        Event::Completed { summary, .. } => Some(summary),
        _ => None,
    })
}

fn transfer(left: &Endpoint, right: &Endpoint, path: &Path, reused: u64) -> Result<()> {
    left.commands.send(Command::Send(vec![path.to_owned()]))?;
    right.approve_batch();
    for peer in [right, left] {
        assert_eq!(receipt(peer).reused_bytes, reused);
    }
    Ok(())
}

#[test]
fn paired_usb_peers_share_the_rate_and_reuse_files_in_both_directions() -> Result<()> {
    use network::{LinkStatus, Transport::*, Usb3Speed::*};
    for (client_knows, rate) in [
        (true, Usb2),
        (false, Usb3(Gbps5)),
        (true, Usb3(Gbps10)),
        (false, Usb3(Gbps20)),
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let known = root.join("known");
        let unknown = root.join("unknown");
        fs::create_dir(&known)?;
        fs::create_dir(&unknown)?;
        let (a, b) = loopback();
        let (a, b) = if client_knows { (a, b) } else { (b, a) };
        let left = endpoint_on(a, client_knows, known.clone(), None, (rate, "usb0"));
        let right = endpoint_on(b, !client_knows, unknown.clone(), None, (Usb, "en3"));
        let code = |event| match event {
            Event::PairCode(code) => Some(code),
            _ => None,
        };
        assert_eq!(left.next(code), right.next(code));
        left.commands.send(Command::Confirm(true))?;
        right.commands.send(Command::Confirm(true))?;
        let detected = right.next(|event| match event {
            Event::Link(LinkStatus::Using(kind, name)) => Some((kind, name)),
            Event::Paired { .. } => panic!("Paired before sharing the USB rate"),
            _ => None,
        });
        assert_eq!(detected, (rate, "en3".to_owned()));
        for peer in [&left, &right] {
            peer.next(|event| matches!(event, Event::Paired { .. }).then_some(()));
        }
        let file = root.join("sample.bin");
        let data = vec![0x8c; (5 * MIB + 19) as usize];
        fs::write(&file, &data)?;
        for (sender, receiver, dir) in [(&left, &right, unknown), (&right, &left, known)] {
            transfer(sender, receiver, &file, 0)?;
            transfer(sender, receiver, &file, data.len() as u64)?;
            assert_eq!(fs::read(dir.join("sample.bin"))?, data);
        }
    }
    Ok(())
}

#[test]
fn distinct_source_names_cannot_reuse_the_same_destination_twice() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (left, right) = connected(root);
    pair(&left, &right);
    let output = root.join("right-output");
    for folder in [false, true] {
        let names = if folder {
            ["Trip", "trip"]
        } else {
            ["Clip.txt", "clip.txt"]
        };
        let mut sources = Vec::new();
        for (parent, name) in ["one", "two", "right-output"]
            .into_iter()
            .zip([names[0], names[1], names[0]])
        {
            let item = root.join(parent).join(name);
            let file = if folder {
                item.join("note.txt")
            } else {
                item.clone()
            };
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, b"same")?;
            if parent != "right-output" {
                sources.push(item);
            }
        }
        left.commands.send(Command::Send(sources))?;
        right.approve_batch();
        receipt(&left);
        receipt(&right);
        let delivered: Vec<_> = fs::read_dir(&output)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|e| {
                !e.file_name().to_string_lossy().starts_with('.') && e.path().is_dir() == folder
            })
            .collect();
        assert_eq!(delivered.len(), 2);
        for item in delivered {
            let path = if folder {
                item.path().join("note.txt")
            } else {
                item.path()
            };
            assert_eq!(fs::read(path)?, b"same");
        }
    }
    Ok(())
}

#[test]
fn identical_files_keep_metadata_and_changed_files_get_a_copy() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (left, right) = connected(root);
    pair(&left, &right);
    let output = root.join("right-output");
    // Exercise a prehashed file and a streaming file across a 64-block boundary.
    for (name, blocks) in [("clip.mp4", 5), ("movie.mov", 70)] {
        let src = root.join(name);
        let dst = output.join(name);
        let copy = output.join(name.replace('.', " (2)."));
        let size = blocks * MIB + 13;
        let original = fs::File::create(&src)?;
        original.set_len(size)?;
        original.write_all_at(b"video", 3 * MIB)?;
        original.write_all_at(b"tail", size - 4)?;
        fs::copy(&src, &dst)?;
        fs::File::open(&dst)?.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(12_345))?;
        let before = fs::metadata(&dst)?;
        let source_time = original.metadata()?.modified()?;
        transfer(&left, &right, &src, size)?;
        assert!(!copy.exists());
        let after = fs::metadata(&dst)?;
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.modified()?, before.modified()?);

        let previous = fs::OpenOptions::new().write(true).open(&dst)?;
        for offset in [0, (blocks - 1) * MIB + 1, size - 1] {
            previous.write_all_at(b"X", offset)?;
        }
        let untouched = fs::read(&dst)?;
        let prior_time = previous.metadata()?.modified()?;
        transfer(&left, &right, &src, (blocks - 2) * MIB)?;
        assert!(fs::read(&copy)? == fs::read(&src)?);
        assert_eq!(original.metadata()?.modified()?, source_time);
        assert!(fs::read(&dst)? == untouched);
        assert_eq!(fs::metadata(&dst)?.modified()?, prior_time);
        assert!(transfer::pending(&output)?.is_empty());
    }
    Ok(())
}

#[test]
fn file_length_changes_reuse_only_complete_matching_ranges() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (left, right) = connected(root);
    pair(&left, &right);
    let output = root.join("right-output");
    for (name, incoming, existing, reused) in [
        ("longer", 5 * MIB + 9, 3 * MIB + 1, 3 * MIB),
        ("shorter", 2 * MIB + 7, 6 * MIB, 2 * MIB + 7),
    ] {
        let src = root.join(name);
        let dst = output.join(name);
        fs::File::create(&src)?.set_len(incoming)?;
        fs::File::create(&dst)?.set_len(existing)?;
        transfer(&left, &right, &src, reused)?;
        assert_eq!(fs::metadata(&dst)?.len(), existing);
        assert_eq!(fs::metadata(&src)?.len(), incoming);
        assert!(fs::read(output.join(format!("{name} (2)")))? == fs::read(src)?);
    }
    Ok(())
}

#[test]
fn duplicate_folder_and_changed_tree_keep_separate_files() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (left, right) = connected(root);
    pair(&left, &right);
    let folder = root.join("Movies");
    let output = root.join("right-output");
    let saved = output.join("Movies");
    let new = output.join("Movies (2)");
    let bytes = 33 * MIB;
    let captions = 130_u64;
    for directory in [&folder, &saved] {
        fs::create_dir_all(directory.join("Season/empty"))?;
        fs::File::create(directory.join("Season/video.mkv"))?.set_len(bytes)?;
        fs::write(directory.join("zero"), [])?;
        fs::write(directory.join("notes"), b"abc")?;
        for n in 0..captions {
            fs::write(directory.join(format!("{n:03}.srt")), n.to_be_bytes())?;
        }
    }
    transfer(&left, &right, &folder, bytes + 8 * captions + 3)?;
    assert!(!new.exists());
    fs::write(folder.join("notes"), b"new")?;
    fs::write(folder.join("Season/new"), b"added")?;
    transfer(&left, &right, &folder, bytes + 8 * captions)?;
    assert!(new.join("Season/empty").is_dir());
    assert!(fs::read(new.join("Season/video.mkv"))? == fs::read(saved.join("Season/video.mkv"))?);
    assert_eq!(fs::read(new.join("notes"))?, b"new");
    assert_eq!(fs::read(new.join("129.srt"))?, 129u64.to_be_bytes());
    assert_eq!(fs::read(new.join("Season/new"))?, b"added");
    assert_eq!(fs::read(saved.join("notes"))?, b"abc");
    assert!(!saved.join("Season/new").exists());
    Ok(())
}

#[test]
fn extra_local_entries_keep_an_otherwise_identical_folder_separate() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (left, right) = connected(root);
    pair(&left, &right);
    let src = root.join("Clips");
    let saved = root.join("right-output/Clips");
    let copy = root.join("right-output/Clips (2)");
    for directory in [&src, &saved] {
        fs::create_dir(directory)?;
        fs::File::create(directory.join("video.mp4"))?.set_len(3 * MIB)?;
        fs::write(directory.join("info"), b"title")?;
    }
    fs::write(saved.join("extra"), b"keep")?;
    transfer(&left, &right, &src, 3 * MIB + 5)?;
    assert_eq!(fs::read(saved.join("extra"))?, b"keep");
    assert!(!copy.join("extra").exists());
    assert_eq!(fs::read(copy.join("info"))?, b"title");
    assert_eq!(fs::metadata(copy.join("video.mp4"))?.len(), 3 * MIB);
    Ok(())
}

#[test]
fn retry_combines_a_verified_prefix_with_matching_later_blocks() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let output = root.join("right-output");
    fs::create_dir(&output)?;
    let src = root.join("video.mkv");
    let dst = output.join("video.mkv");
    let size = 65 * MIB + 17;
    fs::File::create(&src)?.set_len(size)?;
    let previous = fs::File::create(&dst)?;
    previous.set_len(size)?;
    previous.write_all_at(b"different", 60 * MIB)?;
    let paths = std::slice::from_ref(&src);
    let mut batch = transfer::scan_batch(paths, &AtomicBool::new(false), |_, _| {})?;
    batch.enable_streaming(paths)?;
    batch.manifest.offer_compression();
    batch.manifest.reuse_1m = true;
    receive_until_canceled(&batch, &output, |done, _| done >= 40 * MIB)?;
    let pending = transfer::pending(&output)?;
    assert_eq!(pending.len(), 1);
    let partial = output
        .join(".usb-direct-transfer")
        .join(&pending[0].id)
        .join(".resume-0");
    fs::OpenOptions::new()
        .write(true)
        .open(partial)?
        .write_all_at(b"bad", 17 * MIB)?;
    // Resume with a faster connection. The generic peer learns the
    // new rate during pairing without changing the staging key.
    let (client, server) = loopback();
    let left = endpoint_on(
        client,
        true,
        root.to_owned(),
        None,
        (network::Transport::Usb, "en3"),
    );
    let right = endpoint_on(
        server,
        false,
        output.clone(),
        None,
        (network::Transport::Usb3(network::Usb3Speed::Gbps10), "usb0"),
    );
    pair(&left, &right);
    left.commands.send(Command::Send(vec![src.clone()]))?;
    right.approve_batch();
    let first = right.next(|event| match event {
        Event::Progress {
            receiving: true,
            done,
            ..
        } => Some(done),
        _ => None,
    });
    assert_eq!(first, 16 * MIB);
    for peer in [&right, &left] {
        assert_eq!(receipt(peer).reused_bytes, size - first - MIB);
    }
    assert!(fs::read(output.join("video (2).mkv"))? == fs::read(&src)?);
    assert!(fs::read(&dst)? != fs::read(&src)?);
    assert!(transfer::pending(&output)?.is_empty());
    Ok(())
}

#[test]
#[ignore = "assembles and verifies 4 GiB from sparse originals"]
fn changed_block_and_local_tail_above_four_gib() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (left, right) = connected(root);
    pair(&left, &right);
    let output = root.join("right-output");
    let src = root.join("large.bin");
    let dst = output.join("large.bin");
    let boundary = 4_u64 << 30;
    let size = boundary + MIB + 9;
    for path in [&src, &dst] {
        let file = fs::File::create(path)?;
        file.set_len(size)?;
        file.write_all_at(b"unchanged", size - 9)?;
    }
    fs::OpenOptions::new()
        .write(true)
        .open(&src)?
        .write_all_at(b"new", boundary + 45)?;
    transfer(&left, &right, &src, size - MIB)?;
    let result = fs::File::open(output.join("large (2).bin"))?;
    assert_eq!(result.metadata()?.len(), size);
    let mut changed = [0; 3];
    result.read_exact_at(&mut changed, boundary + 45)?;
    assert_eq!(&changed, b"new");
    fs::File::open(dst)?.read_exact_at(&mut changed, boundary + 45)?;
    assert_eq!(changed, [0; 3]);
    let mut tail = [0; 9];
    result.read_exact_at(&mut tail, size - 9)?;
    assert_eq!(&tail, b"unchanged");
    assert!(transfer::pending(&output)?.is_empty());
    Ok(())
}
