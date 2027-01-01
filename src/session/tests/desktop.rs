use super::*;

fn open(
    base: &Path,
    left: Option<&PairingStore>,
    right: Option<&PairingStore>,
) -> (Endpoint, Endpoint) {
    let (a, b) = loopback();
    let output = base.join("output");
    fs::create_dir_all(&output).unwrap();
    (
        endpoint_with_store(a, true, output.clone(), left.cloned().map(|s| (s, false))),
        endpoint_with_store(b, false, output, right.cloned().map(|s| (s, false))),
    )
}

fn cable(base: &Path, a: &PairingStore, b: &PairingStore, auto: [bool; 2]) -> (Endpoint, Endpoint) {
    let (left, right) = loopback();
    let out = base.join("received");
    fs::create_dir_all(&out).unwrap();
    (
        endpoint_with_store(left, true, out.clone(), Some((a.clone(), auto[0]))),
        endpoint_with_store(right, false, out, Some((b.clone(), auto[1]))),
    )
}

#[test]
fn new_direct_desktops_pair_without_prompts_and_keep_transfers_opt_in() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let a = PairingStore::new(base.join("a"));
    let b = PairingStore::new(base.join("b"));
    {
        let (left, right) = cable(base, &a, &b, [true, true]);
        known(&left);
        known(&right);
        assert!(a.remembered()? && b.remembered()?);
        let file = base.join("only-if-accepted.txt");
        fs::write(&file, b"local")?;
        left.commands.send(Command::Send(vec![file]))?;
        right.next(|e| matches!(e, Event::Incoming { .. }).then_some(()));
        right.commands.send(Command::Approve(None))?;
        right.next(|e| matches!(e, Event::IncomingClosed { accepted: false }).then_some(()));
        assert!(!base.join("received/only-if-accepted.txt").exists());
    }
    let (left, right) = cable(base, &b, &a, [true, true]);
    known(&left);
    known(&right);
    Ok(())
}

#[test]
fn a_custom_pairing_directory_is_excluded_from_the_offer_and_transfer() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let folder = base.join("work");
    let app_data = folder.join("custom data");
    let a = PairingStore::new(app_data.clone());
    let b = PairingStore::new(base.join("b"));
    let (left, right) = cable(base, &a, &b, [true, true]);
    known(&left);
    known(&right);
    assert!(a.remembered()?);
    fs::write(folder.join("notes"), b"send this")?;
    let source = SelectedSource::new(folder.clone());
    assert_eq!(
        source.preview(Some(&a), || false)?,
        crate::ItemSize::Folder { files: 1, bytes: 9 }
    );
    left.commands.send_selected(Command::Send(vec![source]))?;
    let bytes = right.next(|e| match e {
        Event::Incoming { bytes, .. } => Some(bytes),
        _ => None,
    });
    assert_eq!(bytes, 9);
    right
        .commands
        .send(Command::Approve(Some(PathBuf::new())))?;
    for peer in [&left, &right] {
        peer.next(|e| matches!(e, Event::Completed { .. }).then_some(()));
    }
    let output = base.join("received/work");
    assert_eq!(fs::read(output.join("notes"))?, b"send this");
    assert!(!output.join("custom data/pairing").exists());
    assert!(a.remembered()?);
    Ok(())
}

#[test]
fn desktop_routes_and_folder_sizes_match_the_approved_transfer() -> Result<()> {
    use crate::ItemSize;
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    // A custom temporary directory can be under the user's home.
    // Only paths shared with the other computer then use "~".
    let displayed = std::env::home_dir()
        .and_then(|home| base.strip_prefix(home).ok())
        .map(|relative| Path::new("~").join(relative))
        .unwrap_or_else(|| base.clone());
    let a = PairingStore::new(base.join("a"));
    let b = PairingStore::new(base.join("b"));
    let (left, right) = cable(&base, &a, &b, [true, true]);
    known(&left);
    known(&right);
    let folder = base.join("source/Trip");
    let note = base.join("Notes.txt");
    fs::create_dir_all(folder.join("Clips"))?;
    fs::write(folder.join("first.png"), [1; 36])?;
    fs::write(folder.join("Clips/video.mp4"), [2; 64])?;
    fs::write(&note, b"notes")?;
    let save = base.join("chosen");
    fs::create_dir(&save)?;
    left.commands.send(Command::Send(vec![folder, note]))?;
    let (offered, bytes) = right.next(|event| match event {
        Event::Incoming { items, bytes } => Some((items, bytes)),
        _ => None,
    });
    assert_eq!(bytes, 105);
    assert_eq!(offered.len(), 2);
    assert_eq!(
        offered[0].parent.as_deref(),
        displayed.join("source").to_str()
    );
    assert_eq!(offered[0].name, "Trip");
    assert_eq!(
        offered[0].size,
        Some(ItemSize::Folder {
            files: 2,
            bytes: 100
        })
    );
    assert_eq!(offered[1].parent.as_deref(), displayed.to_str());
    assert_eq!(offered[1].size, Some(ItemSize::File(5)));
    assert!(!save.join("Trip").exists());
    right.commands.send(Command::Approve(Some(save.clone())))?;
    let (items, destination) = left.next(|event| match event {
        Event::Sending {
            items,
            bytes: 105,
            destination,
        } => Some((items, destination)),
        _ => None,
    });
    assert_eq!(destination.as_deref(), displayed.join("chosen").to_str());
    assert_eq!(items[0].size, offered[0].size);
    assert_eq!(items[0].parent.as_deref(), base.join("source").to_str());
    assert_eq!(items[1].parent.as_deref(), base.to_str());
    for (peer, inbound) in [(&left, false), (&right, true)] {
        let current = peer.next(|event| match event {
            Event::Progress {
                receiving,
                done: 105,
                total: 105,
                file: Some(file),
                ..
            } if inbound == receiving => Some(file),
            Event::Completed { .. } => panic!("Missing final file sample"),
            _ => None,
        });
        assert_eq!((current.root, current.number, current.count), (1, 3, 3));
        assert_eq!(current.path, "Notes.txt");
        assert_eq!((current.done, current.total), (5, 5));
        peer.next(|event| matches!(event, Event::Completed { .. }).then_some(()));
    }
    assert_eq!(fs::read(save.join("Trip/Clips/video.mp4"))?, [2; 64]);
    assert_eq!(fs::read(save.join("Notes.txt"))?, b"notes");
    Ok(())
}

#[test]
fn first_cable_is_mutual_and_never_replaces_a_saved_computer() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let a = PairingStore::new(base.join("a"));
    let b = PairingStore::new(base.join("b"));
    let c = PairingStore::new(base.join("c"));
    for auto in [[true, false], [false, true]] {
        let (left, right) = cable(base, &a, &b, auto);
        assert_eq!(code(&left, false), code(&right, false));
        assert!(!a.remembered()? && !b.remembered()?);
    }
    {
        let (left, right) = cable(base, &a, &b, [true, true]);
        known(&left);
        known(&right);
    }
    for reversed in [false, true] {
        let (left, right) = if reversed {
            cable(base, &c, &a, [true, true])
        } else {
            cable(base, &a, &c, [true, true])
        };
        assert_eq!(code(&left, !reversed), code(&right, reversed));
        assert!(!c.remembered()?);
    }
    let (left, right) = cable(base, &a, &b, [true, true]);
    known(&left);
    known(&right);
    Ok(())
}

fn next(peer: &Endpoint) -> Event {
    peer.events.recv_timeout(Duration::from_secs(6)).unwrap()
}

fn code(peer: &Endpoint, old: bool) -> String {
    match next(peer) {
        Event::PairDevice { code, replacing } => {
            assert_eq!(replacing, old);
            code
        }
        event => panic!("Expected a fresh code, got {event:?}"),
    }
}

fn known(peer: &Endpoint) {
    assert!(matches!(next(peer), Event::Remembered));
    assert!(matches!(next(peer), Event::Paired { .. }));
}

fn remember(base: &Path, a: &PairingStore, b: &PairingStore) -> Result<()> {
    let (left, right) = open(base, Some(a), Some(b));
    assert_eq!(code(&left, false), code(&right, false));
    left.commands.send(Command::ConfirmAndRemember)?;
    assert!(
        left.events
            .recv_timeout(Duration::from_millis(220))
            .is_err()
    );
    assert!(!a.remembered()? && !b.remembered()?);
    right.commands.send(Command::ConfirmAndRemember)?;
    known(&left);
    known(&right);
    Ok(())
}

#[test]
fn one_match_survives_restart_and_role_reversal_but_files_still_need_consent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let store = |name| PairingStore::new(base.join(name));
    remember(base, &store("Mac"), &store("Ubuntu"))?;
    let (ubuntu, mac) = open(base, Some(&store("Ubuntu")), Some(&store("Mac")));
    known(&mac);
    known(&ubuntu);
    let file = base.join("example.txt");
    fs::write(&file, b"only by request")?;
    for (sender, receiver) in [(&mac, &ubuntu), (&ubuntu, &mac)] {
        sender.commands.send(Command::Send(vec![file.clone()]))?;
        receiver.next(|event| matches!(event, Event::Incoming { .. }).then_some(()));
        let dest = base.join("output/example.txt");
        assert!(!dest.exists());
        receiver
            .commands
            .send(Command::Approve(Some(base.join("output"))))?;
        receiver.next(|event| {
            matches!(
                event,
                Event::Completed {
                    receiving: true,
                    ..
                }
            )
            .then_some(())
        });
        sender.next(|event| {
            matches!(
                event,
                Event::Completed {
                    receiving: false,
                    ..
                }
            )
            .then_some(())
        });
        assert_eq!(fs::read(&dest)?, b"only by request");
        fs::remove_file(dest)?;
    }
    Ok(())
}

#[test]
fn forgetting_on_either_side_requires_both_codes_again() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let a = PairingStore::new(base.join("a"));
    let b = PairingStore::new(base.join("b"));
    remember(base, &a, &b)?;
    a.forget()?;
    let (left, right) = open(base, Some(&a), Some(&b));
    assert_eq!(code(&left, false), code(&right, true));
    left.commands.send(Command::ConfirmAndRemember)?;
    right.commands.send(Command::Confirm(false))?;
    assert!(matches!(next(&right), Event::Disconnected));
    assert!(!a.remembered()? && b.remembered()?);
    Ok(())
}

#[test]
fn different_peer_does_not_replace_an_existing_pair_without_both_choices() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let a = PairingStore::new(base.join("a"));
    let b = PairingStore::new(base.join("b"));
    let c = PairingStore::new(base.join("c"));
    remember(base, &a, &b)?;
    {
        let (left, right) = open(base, Some(&a), Some(&c));
        assert_eq!(code(&left, true), code(&right, false));
        left.commands.send(Command::Confirm(true))?;
        right.commands.send(Command::ConfirmAndRemember)?;
        assert!(matches!(next(&left), Event::Paired { .. }));
        assert!(matches!(next(&right), Event::Paired { .. }));
    }
    assert!(!c.remembered()?);
    let (left, right) = open(base, Some(&a), Some(&b));
    known(&left);
    known(&right);
    Ok(())
}

#[test]
fn one_sided_recognition_is_never_enough() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let a = PairingStore::new(base.join("a"));
    let b = PairingStore::new(base.join("b"));
    let c = PairingStore::new(base.join("c"));
    remember(base, &a, &b)?;
    {
        let (left, right) = open(base, Some(&a), Some(&c));
        assert_eq!(code(&left, true), code(&right, false));
        left.commands.send(Command::ConfirmAndRemember)?;
        right.commands.send(Command::ConfirmAndRemember)?;
        known(&left);
        known(&right);
    }
    let (left, right) = open(base, Some(&a), Some(&b));
    assert_eq!(code(&left, true), code(&right, false));
    Ok(())
}

#[test]
fn an_older_peer_still_requires_the_original_code_in_either_role() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let a = PairingStore::new(base.join("a"));
    for (client, server) in [(None, Some(&a)), (Some(&a), None)] {
        let (left, right) = open(base, client, server);
        pair(&left, &right);
    }
    assert!(!a.remembered()?);
    Ok(())
}

#[test]
fn copied_identity_does_not_pair_with_itself() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let a = PairingStore::new(base.join("a"));
    let b = PairingStore::new(base.join("b"));
    remember(base, &a, &b)?;
    let (left, right) = open(base, Some(&a), Some(&a));
    for peer in [&left, &right] {
        assert!(matches!(next(peer), Event::Error(_)));
    }
    Ok(())
}
