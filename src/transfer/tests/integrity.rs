use super::*;

#[test]
fn retry_rechecks_an_earlier_publication_before_confirming() -> Result<()> {
    let from = tempfile::tempdir()?;
    let to = tempfile::tempdir()?;
    let a = from.path().join("a.txt");
    let b = from.path().join("b.txt");
    fs::write(&a, "first")?;
    fs::write(&b, "second")?;
    let batch = prepare(&[a, b])?;
    let (directory, base) = staging_base(to.path(), true)?;
    let stage = base.join(batch.manifest.id()?);
    let mut state = initialize_stage(&base, &stage, &batch.manifest, || Ok(()))?;
    fs::write(stage_item(&stage, 0), b"first")?;
    state.published = vec![Some("a.txt".into()), Some("b.txt".into())];
    write_state(&stage, &state)?;
    publish_group(
        &directory,
        &stage,
        &mut state,
        &batch.manifest.roots,
        &[0],
        || Ok(()),
    )?;
    let mut wire = Exchange::new(b"second");
    let mut moved = false;
    let result = receive(&mut wire, &batch.manifest, to.path(), |done, total| {
        if done < total && !moved {
            assert_eq!(done, 5);
            fs::rename(directory.join("a.txt"), directory.join("moved.txt")).unwrap();
            moved = true;
        }
    });
    assert!(moved);
    assert_eq!(wire.requests(), [1, 1]);
    assert_eq!(pending(to.path())?.len(), 1);
    assert!(!directory.join("b.txt").exists());
    assert!(result.is_err(), "Confirmed despite missing first file");
    Ok(())
}

#[test]
fn retry_rejects_a_staged_file_changed_after_verification() -> Result<()> {
    let from = tempfile::tempdir()?;
    let to = tempfile::tempdir()?;
    let root = from.path().join("photos");
    fs::create_dir(&root)?;
    fs::write(root.join("a.txt"), "first")?;
    fs::write(root.join("b.txt"), "second")?;
    let batch = prepare(&[root])?;
    let mut partial = Exchange::new(b"firstse");
    assert!(receive(&mut partial, &batch.manifest, to.path(), |_, _| {}).is_err());
    let stage = to.path().join(STAGING_DIRECTORY).join(batch.manifest.id()?);
    let part = stage_item(&stage, 0).join("a.txt");
    assert_eq!(fs::read(&part)?, b"first");
    let mut wire = Exchange::new(b"second");
    let result = receive(&mut wire, &batch.manifest, to.path(), |done, total| {
        if done < total {
            fs::write(&part, b"WRONG").unwrap();
        }
    });
    assert_eq!(wire.requests(), [1, 2]);
    assert!(!to.path().join("photos").exists());
    assert!(
        result.is_err(),
        "Published data different from the approved contents"
    );
    Ok(())
}

#[test]
fn first_copy_rechecks_early_files_before_publishing() -> Result<()> {
    let from = tempfile::tempdir()?;
    let to = tempfile::tempdir()?;
    let root = from.path().join("album");
    fs::create_dir(&root)?;
    fs::write(root.join("a.txt"), b"first")?;
    let later = vec![7; 2 * CHUNK];
    fs::write(root.join("b.mov"), &later)?;
    let batch = prepare(&[root])?;
    let stage = to.path().join(STAGING_DIRECTORY).join(batch.manifest.id()?);
    let earlier = stage_item(&stage, 0).join("a.txt");
    let mut data = b"first".to_vec();
    data.extend(&later);
    let mut wire = Exchange::new(&data);
    let mut changed = false;
    let result = receive(&mut wire, &batch.manifest, to.path(), |done, total| {
        if done > 5 && done < total && !changed {
            assert_eq!(fs::read(&earlier).unwrap(), b"first");
            fs::write(&earlier, b"WRONG").unwrap();
            changed = true;
        }
    });
    assert!(changed);
    assert_eq!(wire.requests(), [2, 1, 2]);
    assert!(!to.path().join("album").exists());
    assert!(result.is_err(), "First copy published changed bytes");
    Ok(())
}

#[test]
fn edits_to_an_active_download_stop_publication() -> Result<()> {
    let from = tempfile::tempdir()?;
    let to = tempfile::tempdir()?;
    let file = from.path().join("video.bin");
    let contents = vec![7; 3 * CHUNK];
    fs::write(&file, &contents)?;
    let batch = prepare(&[file])?;
    let stage = to.path().join(STAGING_DIRECTORY).join(batch.manifest.id()?);
    let mut wire = Exchange::new(&contents);
    let mut changed = false;
    let result = receive(&mut wire, &batch.manifest, to.path(), |done, total| {
        if done > 0 && done < total && !changed {
            let active = fs::read_dir(&stage)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".partial-")
                })
                .unwrap();
            OpenOptions::new()
                .write(true)
                .open(active)
                .unwrap()
                .write_all(b"edited")
                .unwrap();
            changed = true;
        }
    });
    assert!(changed);
    assert!(
        result.is_err(),
        "Confirmed despite an edit to the active partial"
    );
    assert!(!to.path().join("video.bin").exists());
    Ok(())
}

#[test]
fn unlisted_files_in_a_staged_folder_stop_publication() -> Result<()> {
    let from = tempfile::tempdir()?;
    let to = tempfile::tempdir()?;
    let folder = from.path().join("album");
    fs::create_dir_all(folder.join("day1"))?;
    fs::write(folder.join("day1/notes.txt"), b"hello")?;
    let batch = prepare(&[folder])?;
    let stage = to.path().join(STAGING_DIRECTORY).join(batch.manifest.id()?);
    let extra = stage_item(&stage, 0).join("day1/extra.txt");
    let mut wire = Exchange::new(b"hello");
    let mut changed = false;
    let result = receive(&mut wire, &batch.manifest, to.path(), |done, _| {
        if done > 0 && !changed {
            fs::write(&extra, b"unverified").unwrap();
            changed = true;
        }
    });
    assert!(changed);
    assert!(result.is_err(), "Published an unlisted file");
    assert!(!to.path().join("album").exists());
    assert_eq!(fs::read(extra)?, b"unverified");
    Ok(())
}
