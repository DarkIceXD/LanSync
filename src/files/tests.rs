use super::{
    batch::New,
    work::{Move, respell},
    *,
};
use crate::control::Event;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// A sync folder.
struct Folder {
    root: TempDir,
    id: [u8; 16],
}

impl Folder {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let id = Tree::register(root.path())?;
        Ok(Self { root, id })
    }

    fn open<'a>(&self, control: &'a Control) -> Result<Tree<'a>> {
        Tree::open(self.root.path(), self.id, control)
    }

    fn write(&self, path: &str, content: &str) -> Result<()> {
        let path = self.root.path().join(path);
        fs::create_dir_all(path.parent().unwrap())?;
        Ok(fs::write(path, content)?)
    }

    fn read(&self, path: &str) -> io::Result<String> {
        fs::read_to_string(self.root.path().join(path))
    }

    fn waiting(&self, folder: &str) -> usize {
        let folder = self.root.path().join(WORK).join(folder);
        fs::read_dir(folder).map_or(0, |entries| entries.count())
    }
}

fn quiet() -> Control {
    Control::new(|_| ())
}

fn digest(content: &str) -> Digest {
    let mut hash = Xxh3::new();
    hash.update(content.as_bytes());
    Digest::of(&hash)
}

fn content(text: &str) -> Content {
    Content {
        hash: digest(text),
        size: text.len() as u64,
    }
}

fn arrive(batch: &mut Batch, path: &str, text: &str) -> Result<Incoming> {
    let mut incoming = batch.incoming(path, content(text), 0)?;
    incoming.write(text.as_bytes())?;
    incoming.finish()?;
    Ok(incoming)
}

// Stores each content under its path, in place of the former one if there is any.
fn store(tree: &Tree, files: &[(&str, Option<&str>, &str)]) -> Result<Vec<Result<()>>> {
    let mut batch = tree.batch();
    let arrived = files
        .iter()
        .map(|(path, _, new)| arrive(&mut batch, path, new));
    let arrived = arrived.collect::<Result<Vec<_>>>()?;
    let changes: Vec<_> = files
        .iter()
        .zip(&arrived)
        .map(|((path, former, _), new)| Change {
            path,
            former: former.map(digest),
            new: Some(new.ready()),
            keep_as: None,
        })
        .collect();
    Ok(batch.apply(&changes))
}

fn delete(tree: &Tree, path: &str, former: &str) -> Result<()> {
    let change = Change {
        path,
        former: Some(digest(former)),
        new: None,
        keep_as: None,
    };
    tree.batch().apply(&[change]).pop().unwrap()
}

#[test]
fn rejects_escaping_and_reserved_paths() {
    for path in [
        "",
        "../x",
        "/x",
        "a/./b",
        "a//b",
        "a/",
        "a/.lansync-work/owner",
        ".LANSYNC-WORK/incoming",
        "a\0b",
    ] {
        assert!(check_path(path).is_err(), "{path:?}");
    }
    assert!(check_path("photo album/.hidden/猫.jpg").is_ok());
}

#[test]
fn unchanged_files_are_read_once_more_and_then_never_again() -> Result<()> {
    let folder = Folder::new()?;
    let control = quiet();
    folder.write("item", "original")?;
    let bytes = |tree: &Tree| tree.scan().map(|scan| scan.hashed_bytes);
    let tree = folder.open(&control)?;
    assert_eq!(tree.scan()?.files["item"], content("original"));
    assert_eq!(bytes(&tree)?, 0);
    assert!(tree.learned().is_none());
    // The file was quiet for long enough to rule out a hidden change.
    if let Some(item) = tree.observed.borrow_mut().get_mut("item") {
        item.since -= SETTLE;
    }
    assert_eq!((bytes(&tree)?, bytes(&tree)?), (8, 0));
    let learned = tree.learned().context("nothing to remember")?;
    assert!(tree.learned().is_none());
    drop(tree);
    // Neither does a restart read it again.
    let saved = serde_json::to_string(&learned)?;
    let tree = folder.open(&control)?;
    tree.recall(serde_json::from_str(&saved)?);
    assert_eq!(bytes(&tree)?, 0);
    folder.write("item", "modified")?;
    let scan = tree.scan()?;
    assert_eq!(scan.hashed_bytes, 8);
    assert_eq!(scan.files["item"], content("modified"));
    fs::remove_file(folder.root.path().join("item"))?;
    assert!(tree.scan()?.files.is_empty());
    assert!(tree.observed.borrow().is_empty());
    Ok(())
}

#[test]
fn received_files_need_not_be_read() -> Result<()> {
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    for result in store(&tree, &[("a", None, "one"), ("sub/b", None, "two")])? {
        result?;
    }
    let scan = tree.scan()?;
    assert_eq!((scan.files.len(), scan.hashed_bytes), (2, 0));
    assert_eq!(scan.files["sub/b"], content("two"));
    Ok(())
}

#[test]
#[cfg(windows)]
fn a_file_that_another_program_keeps_to_itself_waits() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    for name in ["open", "other"] {
        folder.write(name, name)?;
    }
    let files = tree.scan()?.files;
    const FILE_SHARE_READ: u32 = 1;
    for (share, changing) in [(0, 1), (FILE_SHARE_READ, 0)] {
        tree.observed.borrow_mut().clear();
        let open = File::options()
            .read(true)
            .share_mode(share)
            .open(folder.root.path().join("open"))?;
        let scan = tree.scan()?;
        assert_eq!(
            (scan.skipped.len(), scan.files.len()),
            (changing, 2 - changing)
        );
        assert!(scan.skipped.values().all(|r| *r == Reason::Changing));
        assert!(!tree.search().deleted("open")?);
        let error = delete(&tree, "open", "open").unwrap_err();
        assert!(error.is::<Changing>(), "{error:#}");
        let replaced = store(&tree, &[("open", Some("open"), "new")])?.remove(0);
        assert!(replaced.unwrap_err().is::<Changing>());
        drop(open);
    }
    assert_eq!(tree.scan()?.files, files);
    Ok(())
}

#[test]
#[cfg(unix)]
fn what_cannot_sync_does_not_hold_up_the_rest() -> Result<()> {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    for path in ["good", "secret", "closed/file", "open/file"] {
        folder.write(path, "data")?;
    }
    let path = |name: &str| folder.root.path().join(name);
    let mode = |name: &str, mode| fs::set_permissions(path(name), PermissionsExt::from_mode(mode));
    let name = OsStr::from_bytes(b"bad\xff");
    fs::write(folder.root.path().join(name), "data")?;
    mode("secret", 0)?;
    mode("closed", 0)?;
    if fs::read(path("secret")).is_ok() {
        return Ok(()); // Nothing is closed to an administrator.
    }
    let scan = tree.scan()?;
    mode("closed", 0o755)?;
    assert_eq!(scan.files.keys().collect::<Vec<_>>(), ["good", "open/file"]);
    let skipped: Vec<_> = scan.skipped.keys().map(String::as_str).collect();
    assert_eq!(skipped, ["bad\u{fffd}", "closed", "secret"]);
    let denied = Reason::blocked("access was denied; check the permissions");
    assert_eq!(scan.reason("closed/file"), Some(&denied));
    assert_eq!(scan.reason("secret"), Some(&denied));
    assert_eq!(scan.reason("closed too"), None);
    Ok(())
}

#[test]
#[cfg(unix)]
fn one_file_that_cannot_be_stored_leaves_the_others_alone() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    folder.write("closed/old", "old")?;
    folder.write("stale", "edited since")?;
    folder.write("taken/file", "data")?;
    let closed = folder.root.path().join("closed");
    fs::set_permissions(&closed, PermissionsExt::from_mode(0o555))?;
    if fs::write(closed.join("probe"), "").is_ok() {
        return Ok(()); // Nothing is closed to an administrator.
    }
    let mut room = Room::default();
    let mut obstacle = |path| tree.obstacle(path, Some(content("x")), 0, &mut room);
    assert!(obstacle("closed/new").is_some());
    assert!(obstacle("open/new").is_none());
    let results = store(
        &tree,
        &[
            ("a", None, "1"),
            ("closed/new", None, "2"),
            ("closed/old", Some("old"), "3"),
            ("stale", Some("as scanned"), "4"),
            ("taken", None, "5"),
            ("z/new", None, "6"),
        ],
    )?;
    fs::set_permissions(&closed, PermissionsExt::from_mode(0o755))?;
    let failed: Vec<_> = results.iter().map(Result::is_err).collect();
    assert_eq!(failed, [false, true, true, true, true, false]);
    let reason = |slot: usize| Reason::of(results[slot].as_ref().unwrap_err());
    let denied = Reason::blocked("access was denied; check the permissions");
    assert_eq!((reason(1), reason(2)), (denied.clone(), denied));
    assert_eq!(reason(3), Reason::Changing);
    assert!(matches!(reason(4), Reason::Blocked(text) if text.contains("a folder named")));
    for (path, expected) in [
        ("a", "1"),
        ("closed/old", "old"),
        ("stale", "edited since"),
        ("taken/file", "data"),
        ("z/new", "6"),
    ] {
        assert_eq!(folder.read(path)?, expected);
    }
    assert_eq!(
        (folder.waiting("saved"), folder.waiting("incoming")),
        (0, 0)
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn files_keep_their_permissions() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    let path = |name: &str| folder.root.path().join(name);
    let mode = |name: &str| -> io::Result<u32> {
        Ok(fs::metadata(path(name))?.permissions().mode() & 0o777)
    };
    for (name, bits) in [("script", 0o755), ("private", 0o600)] {
        folder.write(name, "old")?;
        fs::set_permissions(path(name), PermissionsExt::from_mode(bits))?;
    }
    folder.write("usual/file", "")?;
    let files = [
        ("script", Some("old"), "new"),
        ("private", Some("old"), "new"),
        ("folder/file", None, "new"),
    ];
    for result in store(&tree, &files)? {
        result?;
    }
    assert_eq!((mode("script")?, mode("private")?), (0o755, 0o600));
    // Others can read a new file if they can read those that programs create.
    assert_eq!(mode("folder/file")?, mode("usual/file")?);
    assert_eq!(mode("folder")?, mode("usual")?);
    assert_eq!(mode(WORK)?, 0o700);
    Ok(())
}

#[test]
fn only_the_rest_of_a_file_needs_space() -> Result<()> {
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    let file = |size| {
        Some(Content {
            size,
            ..content("")
        })
    };
    let mut room = Room::default();
    assert!(tree.obstacle("a", file(0), 0, &mut room).is_none());
    room.drives.values_mut().for_each(|free| *free = 6);
    assert!(tree.obstacle("a", file(10), 3, &mut room).is_some());
    assert!(tree.obstacle("a", file(10), 4, &mut room).is_none());
    assert!(tree.obstacle("b", file(1), 0, &mut room).is_some());
    Ok(())
}

#[test]
fn a_large_file_continues_where_it_stopped() -> Result<()> {
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    let text = "0123456789abcdef".repeat(LARGE as usize / 16 + 1);
    let (first, rest) = text.split_at(LARGE as usize / 2);
    let new = content(&text);
    let mut batch = tree.batch();
    assert_eq!(batch.arrived("a/file", new), 0);
    batch.incoming("a/file", new, 0)?.write(first.as_bytes())?;
    drop(batch);
    tree.scan()?;
    // The same content continues even under another name.
    let mut batch = tree.batch();
    assert_eq!(batch.arrived("b", new), first.len() as u64);
    assert_eq!(batch.arrived("twin", new), 0, "it is used up by then");
    let mut incoming = batch.incoming("b", new, first.len() as u64)?;
    incoming.write(rest.as_bytes())?;
    incoming.finish()?;
    let change = Change {
        path: "b",
        former: None,
        new: Some(incoming.ready()),
        keep_as: None,
    };
    batch.apply(&[change]).remove(0)?;
    drop(incoming);
    assert_eq!(tree.scan()?.files["b"], new);
    assert_eq!(folder.waiting("partial"), 0);
    // What turns out to be something else has to start over.
    let mut incoming = batch.incoming("c", new, 0)?;
    incoming.write(rest.as_bytes())?;
    assert!(incoming.finish().unwrap_err().is::<Changing>());
    drop(incoming);
    assert_eq!(folder.waiting("partial"), 0);
    Ok(())
}

#[test]
fn folders_left_empty_can_be_deleted_normally() -> Result<()> {
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    store(&tree, &[("album/2024/photo", None, "data")])?.remove(0)?;
    let album = folder.root.path().join("album");
    // There is one work folder, not one in every folder.
    assert_eq!(fs::read_dir(album.join("2024"))?.count(), 1);
    delete(&tree, "album/2024/photo", "data")?;
    assert!(tree.scan()?.files.is_empty());
    // A file may take the name of a folder that holds nothing any more.
    store(&tree, &[("album", None, "file")])?.remove(0)?;
    assert_eq!(folder.read("album")?, "file");
    assert!(folder.root.path().join(WORK).is_dir());
    Ok(())
}

#[test]
fn an_interrupted_change_is_undone_or_completed() -> Result<()> {
    let folder = Folder::new()?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    let control = Control::new(move |event| seen.lock().unwrap().push(event));
    let tree = folder.open(&control)?;
    let new = Some(digest("new"));
    let moves: Vec<_> = [
        ("before", new, None),
        ("deleted", None, None),
        ("replaced", new, None),
        ("both", new, Some("both 2")),
        ("reused", new, None),
        ("gone/file", new, None),
    ]
    .into_iter()
    .enumerate()
    .map(|(slot, (path, new, keep_as))| Move {
        slot,
        path: path.to_owned(),
        new,
        keep_as: keep_as.map(str::to_owned),
    })
    .collect();
    // Model a process that stopped once all of them had made way.
    let saved = tree.work.save(&moves)?;
    for slot in 0..moves.len() {
        saved.dir.write_new(&slot.to_string())?.write_all(b"old")?;
    }
    drop(saved);
    for (path, content) in [("replaced", "new"), ("both", "new"), ("reused", "edited")] {
        folder.write(path, content)?;
    }
    let scan = tree.scan()?;
    assert!(scan.skipped.is_empty());
    for (path, expected) in [
        ("before", "old"),
        ("deleted", "old"),
        ("replaced", "new"),
        ("both", "new"),
        ("both 2", "old"),
        ("reused", "edited"),
    ] {
        assert_eq!(folder.read(path)?, expected, "{path}");
    }
    // Neither the editor's file nor the one without a folder may get lost.
    let rescued = |path: &&String| path.starts_with("lansync-recovered-");
    assert_eq!(scan.files.keys().filter(rescued).count(), 2);
    let mut names: Vec<_> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            Event::Recovered { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    names.sort(); // Each file system lists them in an order of its own.
    assert_eq!(names, ["gone/file", "reused"]);
    assert_eq!(folder.waiting("saved"), 0);
    Ok(())
}

#[test]
fn a_folder_can_change_its_spelling() -> Result<()> {
    let folder = Folder::new()?;
    folder.write("album/photo", "photo")?;
    // Where names do not ignore case, these differ, but the steps are the same.
    respell(&Dir::open(folder.root.path())?, "album")?;
    assert_eq!(folder.read("album/photo")?, "photo");
    assert_eq!(fs::read_dir(folder.root.path())?.count(), 2); // One is the work folder.
    Ok(())
}

#[test]
fn stopping_leaves_every_file_in_its_place() -> Result<()> {
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    folder.write("item", "original")?;
    tree.scan()?;
    control.stop();
    assert!(tree.scan().is_err());
    assert!(delete(&tree, "item", "original").is_err());
    assert_eq!(folder.read("item")?, "original");
    Ok(())
}

#[test]
fn a_choice_keeps_what_the_user_wants() -> Result<()> {
    let copy = "docs/a (conflict from PC, ab12).txt";
    let choice = Choice::parse(copy).unwrap();
    for (keep, original, expected) in [
        (Keep::Original, true, vec![("a.txt", "mine")]),
        (Keep::Copy, true, vec![("a.txt", "theirs")]),
        (Keep::Copy, false, vec![("a.txt", "theirs")]),
        (
            Keep::Both,
            true,
            vec![
                ("a (PC 2).txt", "theirs"),
                ("a (PC).txt", "taken"),
                ("a.txt", "mine"),
            ],
        ),
    ] {
        let folder = Folder::new()?;
        let control = Control::new(|event| panic!("{event}"));
        let tree = folder.open(&control)?;
        folder.write(copy, "theirs")?;
        if original {
            folder.write("docs/a.txt", "mine")?;
        } else {
            // The only version left must not go away.
            assert!(tree.settle(&choice, Keep::Original).is_err());
        }
        if keep == Keep::Both {
            folder.write("docs/a (PC).txt", "taken")?;
        }
        tree.settle(&choice, keep)?;
        tree.settle(&choice, keep)?;
        // The scan would also bring back what is left in a work folder.
        let files = tree.scan()?.files;
        let names: Vec<_> = files.keys().map(|path| &path["docs/".len()..]).collect();
        let expected_names: Vec<_> = expected.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, expected_names);
        for (name, content) in expected {
            assert_eq!(folder.read(&format!("docs/{name}"))?, content);
        }
    }
    Ok(())
}

#[test]
fn a_choice_that_fails_loses_neither_version() -> Result<()> {
    let folder = Folder::new()?;
    let control = quiet();
    let tree = folder.open(&control)?;
    let copy = "a (conflict from PC, ab12)";
    folder.write("a", "mine")?;
    folder.write(copy, "theirs")?;
    // Dropping a file that was there before must not delete it.
    drop(New::existing(tree.dir.try_clone()?, copy, &control)?);
    control.stop();
    for keep in [Keep::Original, Keep::Copy] {
        assert!(tree.settle(&Choice::parse(copy).unwrap(), keep).is_err());
        assert_eq!(folder.read("a")?, "mine");
        assert_eq!(folder.read(copy)?, "theirs");
    }
    Ok(())
}
