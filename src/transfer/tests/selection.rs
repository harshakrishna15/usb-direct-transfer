use super::*;

#[test]
fn source_preview_and_offer_exclude_pairing_data_but_keep_ordinary_files() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let parent = temp.path().join("example-home");
    let settings = parent.join(".local/share/usb-direct-transfer/pairing");
    fs::create_dir_all(&settings)?;
    fs::write(parent.join("notes.txt"), b"copy me")?;
    let marker = settings.join("computer.json");
    fs::write(&marker, b"dummy marker only")?;
    fs::write(settings.join(".temporary"), b"dummy")?;
    let ordinary = parent.join("pairing");
    fs::create_dir(&ordinary)?;
    fs::write(ordinary.join("computer.json"), b"keep")?;

    let preview = ItemSize::read(&parent, || false)?;
    assert_eq!(
        preview,
        ItemSize::Folder {
            files: 2,
            bytes: 11
        }
    );
    let batch = prepare(std::slice::from_ref(&parent))?;
    assert_eq!(batch.items()[0].size, Some(preview));
    assert_eq!(batch.manifest.skipped.len(), 1);
    assert!(batch.manifest.skipped[0].contains("private pairing data"));
    assert!(
        batch
            .sources
            .iter()
            .flatten()
            .all(|s| !s.path.starts_with(&settings))
    );

    let mut choices = vec![settings.clone(), marker];
    #[cfg(unix)]
    {
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&settings, &alias)?;
        choices.push(alias.join("computer.json"));
    }
    for choice in choices {
        assert!(ItemSize::read(&choice, || false).is_err());
        assert!(prepare(&[choice]).is_err());
    }
    Ok(())
}

#[test]
fn staging_marker_protects_recovery_files_even_with_a_different_case() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("backup");
    let recovery = root.join(STAGING_DIRECTORY.to_ascii_uppercase());
    fs::create_dir_all(&recovery)?;
    fs::write(recovery.join("format"), STAGING_MARKER)?;
    let partial = recovery.join("partial");
    fs::write(&partial, b"incomplete")?;
    let ordinary = root.join("other").join(STAGING_DIRECTORY);
    fs::create_dir_all(&ordinary)?;
    fs::write(ordinary.join("format"), b"ordinary")?;
    assert!(prepare(&[partial]).is_err());
    let batch = prepare(&[root])?;
    assert_eq!(batch.manifest.skipped.len(), 1);
    assert_eq!(batch.bytes, 8);
    Ok(())
}

#[test]
fn a_queued_folder_rejects_changes_deep_in_the_previewed_tree() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let folder = temp.path().join("album");
    let nested = folder.join("album/Day 1");
    fs::create_dir_all(&nested)?;
    let file = nested.join("photo.txt");
    fs::write(&file, b"before")?;
    let cancel = AtomicBool::new(false);
    let selection = [SelectedSource::new(folder.clone())];
    let preview = selection[0].preview(None, || false)?;
    let batch = scan_selected(&selection, None, &cancel, |_, _| {})?;
    assert_eq!(batch.items()[0].size, Some(preview));
    #[cfg(unix)]
    replace_with_same_metadata(&file)?;
    #[cfg(not(unix))]
    fs::write(&file, b"new version")?;
    let error = scan_selected(&selection, None, &cancel, |_, _| {})
        .err()
        .context("Accepted a changed folder")?;
    assert!(
        matches!(crate::SessionError::from(error), crate::SessionError::SelectionChanged(p) if p == folder)
    );
    assert!(prepare(&[folder]).is_ok(), "A fresh selection should work");
    Ok(())
}

#[test]
fn a_bare_relative_filename_remains_selectable() -> Result<()> {
    let path = PathBuf::from("Cargo.toml");
    let preview = ItemSize::read(&path, || false)?;
    assert_eq!(prepare(&[path])?.items()[0].size, Some(preview));
    Ok(())
}
