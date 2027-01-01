use super::*;

#[test]
fn retry_sets_aside_a_damaged_journal_without_overwriting_files() -> Result<()> {
    let from = tempfile::tempdir()?;
    let file = from.path().join("notes.txt");
    fs::write(&file, b"first")?;
    let batch = prepare(&[file])?;
    let id = batch.manifest.id()?;
    for damage in [
        Some("{"),
        Some(r#"{"version":1,"paths":[[[]]],"published":["other.txt"]}"#),
        Some(r#"{"version":1,"paths":[[]],"published":[null]}"#),
        None,
    ] {
        let to = tempfile::tempdir()?;
        let (directory, base) = staging_base(to.path(), true)?;
        let stage = base.join(&id);
        initialize_stage(&base, &stage, &batch.manifest, || Ok(()))?;
        fs::write(stage_item(&stage, 0), b"partial")?;
        fs::write(directory.join("notes.txt"), b"already published")?;
        let record = stage.join("state.json");
        match damage {
            Some(text) => fs::write(&record, text)?,
            None => fs::remove_file(&record)?,
        }
        assert_eq!(pending(to.path())?[0].id, id);
        assert!(confirm_receipt(to.path(), &batch.manifest).is_err());
        let mut wire = Exchange::new(b"first");
        let summary = receive(&mut wire, &batch.manifest, to.path(), |_, _| {})?;
        assert_eq!(wire.requests(), [1, 0, PUBLISHED as u32]);
        assert!(summary.skipped[0].contains("set aside"));
        assert_eq!(fs::read(directory.join("notes.txt"))?, b"already published");
        assert_eq!(fs::read(directory.join("notes (2).txt"))?, b"first");
        confirm_receipt(to.path(), &batch.manifest)?;
        assert!(pending(to.path())?.is_empty());
        let saved = base.join(format!(".damaged-{id}-1"));
        assert_eq!(fs::read(stage_item(&saved, 0))?, b"partial");
    }
    Ok(())
}

#[test]
fn discard_preserves_each_unreadable_journal_and_frees_the_transfer_id() -> Result<()> {
    let to = tempfile::tempdir()?;
    let (_, base) = staging_base(to.path(), true)?;
    let id = "a".repeat(64);
    let stage = base.join(&id);
    for n in 1..=2 {
        fs::create_dir(&stage)?;
        fs::write(stage.join("state.json"), b"{")?;
        fs::write(stage_item(&stage, 0), [n])?;
        let lock = Destination::open(to.path())?;
        assert!(discard(to.path(), &id).is_err());
        drop(lock);
        discard(to.path(), &id)?;
        assert!(pending(to.path())?.is_empty());
        assert!(!stage.exists());
    }
    for n in 1..=2 {
        let saved = base.join(format!(".damaged-{id}-{n}"));
        assert_eq!(fs::read(stage_item(&saved, 0))?, [n]);
    }
    Ok(())
}

#[test]
fn unknown_or_linked_journals_are_left_in_place() -> Result<()> {
    let from = tempfile::tempdir()?;
    let to = tempfile::tempdir()?;
    let file = from.path().join("notes.txt");
    fs::write(&file, b"first")?;
    let batch = prepare(&[file])?;
    let id = batch.manifest.id()?;
    let (_, base) = staging_base(to.path(), true)?;
    let stage = base.join(&id);
    fs::create_dir(&stage)?;
    let record = stage.join("state.json");
    let check = || -> Result<()> {
        assert!(discard(to.path(), &id).is_err());
        let mut wire = Exchange::new(b"first");
        assert!(receive(&mut wire, &batch.manifest, to.path(), |_, _| {}).is_err());
        assert!(wire.requests().is_empty());
        assert!(stage.is_dir());
        assert!(!to.path().join("notes.txt").exists());
        Ok(())
    };
    fs::write(&record, r#"{"version":2,"new_layout":[]}"#)?;
    check()?;
    fs::write(&record, r#"{"version":2,"paths":[],"published":[]}"#)?;
    check()?;
    #[cfg(unix)]
    {
        fs::remove_file(&record)?;
        let unrelated = from.path().join("unrelated");
        fs::write(&unrelated, b"private data")?;
        std::os::unix::fs::symlink(&unrelated, &record)?;
        check()?;
        assert_eq!(fs::read(unrelated)?, b"private data");
        assert!(record.is_symlink());
    }
    Ok(())
}
