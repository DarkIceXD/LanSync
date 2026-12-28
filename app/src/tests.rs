//! Exercise the real screen and engine against temporary profiles.
use super::*;
use lansync::{Control, Options, Store, run};
use nsh_core::{
    element::Root,
    platform::{Idiom, Os},
};
use nsh_engine::EngineConfig;
use nsh_testing::{DialogAnswer, Headless};
use session::Status;
use std::{
    fs,
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::Path,
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

fn root() -> Root {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../nsh.json")).expect("nsh.json");
    Root::of::<App>()
        .capabilities_json(&manifest["capabilities"].to_string())
        .tokens(
            nsh_base::Theme::from_json(include_str!("../assets/theme.json"))
                .expect("theme.json")
                .into_tokens(),
        )
}

// Pairs one device with the running session.
fn sync_guest(folder: &Path, code: &str, port: u16) {
    let store = Store::open(&folder.with_extension("state")).unwrap();
    let name = folder.file_name().unwrap().to_str().unwrap();
    store.join(folder, name, code).unwrap();
    drop(store);
    visit(folder, port);
}

// Syncs a paired device with the running session once.
fn visit(folder: &Path, port: u16) {
    let store = Store::open(&folder.with_extension("state")).unwrap();
    let options = Options {
        connect: Some(lansync::parse_address(&format!("127.0.0.1:{port}")).unwrap()),
        once: true,
        ..Options::default()
    };
    assert_eq!(run(&store, options, &Control::new(|_| ())).unwrap(), 0);
}

// Forwards one connection to the port at about 2 MB/s in each direction.
fn slow_link(port: u16) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let link = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let near = listener.accept().unwrap().0;
        let far = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let back = (far.try_clone().unwrap(), near.try_clone().unwrap());
        for (mut from, mut to) in [(near, far), back] {
            thread::spawn(move || {
                let mut buffer = [0; 32 * 1024];
                while let Ok(size @ 1..) = from.read(&mut buffer) {
                    thread::sleep(Duration::from_millis(15));
                    if to.write_all(&buffer[..size]).is_err() {
                        break;
                    }
                }
                let _ = to.shutdown(Shutdown::Both);
            });
        }
    });
    link
}

fn port(session: &Session) -> u16 {
    session.live().port
}

#[test]
fn desktop_pairing_sync_and_window_lifecycle() {
    let dir = tempdir().unwrap();
    let folder = dir.path().join("sync");
    let session = Session::new(dir.path().join("profile"));
    assert!(SESSION.set(session.clone()).is_ok());
    let invitation = || session.profile().unwrap().unwrap().invitation.unwrap();
    let open = || {
        let mut config = EngineConfig::new(root());
        config.environment.os = if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        };
        config.environment.idiom = Idiom::Desktop;
        config.viewport = Size::new(px(680.0), px(1100.0));
        Headless::start(config).unwrap()
    };
    let mut app = open();
    app.wait_for("Pair a device").unwrap();
    assert_eq!(app.window_ids().unwrap(), ["main"]);
    app.on_open_dialog(vec![folder.clone()]).unwrap();
    app.press("Choose folder").unwrap();
    app.wait_for(folder.to_str().unwrap()).unwrap();
    app.press("Create invitation").unwrap();
    app.wait_for("Copy code").unwrap();
    // A code that nobody is to use any more goes away, and another one takes its place.
    let cancelled = invitation();
    assert!(app.screen().shows(&cancelled));
    app.press("Cancel code").unwrap();
    app.wait_for_gone("Copy code", Duration::from_secs(3))
        .unwrap();
    app.press("Add device").unwrap();
    app.wait_for("Copy code").unwrap();
    let code = invitation();
    assert_ne!(code, cancelled);
    assert!(app.screen().shows(&code));
    let shown = app.screen().texts().join("\n");
    assert!(shown.contains("It works for one device, until "), "{shown}");
    app.press("Copy code").unwrap();
    app.wait_for("Code copied").unwrap();
    assert_eq!(app.screen().clipboard(), Some(code.as_str()));
    fs::write(folder.join("notes"), "shared").unwrap();
    // A committed pairing refreshes the invitation and device count.
    for count in 1..=2 {
        let invitation = invitation();
        assert_eq!(invitation == code, count == 1);
        // Handing out a code starts sync, or restarts it.
        app.wait_for("Looking for devices").unwrap();
        let guest = dir.path().join(format!("guest-{count}"));
        if count == 1 {
            fs::create_dir(&guest).unwrap();
            fs::write(guest.join("video"), vec![7; 6_000_000]).unwrap();
            let link = slow_link(port(&session));
            let (guest, code) = (guest.clone(), invitation.clone());
            let transfer = thread::spawn(move || sync_guest(&guest, &code, link));
            app.wait_for("Syncing").unwrap();
            assert!(app.screen().matches("role:progressbar").unwrap());
            let shown = app.screen().texts().join("\n");
            assert!(shown.contains(" of 6.0 MB · "), "{shown}");
            transfer.join().unwrap();
        } else {
            sync_guest(&guest, &invitation, port(&session));
        }
        assert_eq!(fs::read_to_string(guest.join("notes")).unwrap(), "shared");
        app.wait_for("Synced").unwrap();
        assert!(!app.screen().matches("role:progressbar").unwrap());
        app.wait_for("Received video from guest-1").unwrap();
        // The second guest also lacks the video.
        let sent = ["Sent notes to guest-1", "Sent 2 files to guest-2"][count - 1];
        app.wait_for(sent).unwrap();
        app.wait_for(&format!("Synced {}", session.live().last_sync))
            .unwrap();
        app.wait_for(&format!("Paired with guest-{count}")).unwrap();
        app.wait_for("Add device").unwrap();
        assert!(!app.screen().shows(&invitation));
        if count == 2 {
            app.wait_for(&format!(
                "2 paired devices\nLast sync {}",
                session.live().last_sync
            ))
            .unwrap();
        }
        if count == 1 {
            app.press("Add device").unwrap();
            app.wait_for("Copy code").unwrap();
        }
    }
    app.on_dialog(|_| DialogAnswer::Press("Cancel".into()));
    app.press("Unpair this device").unwrap();
    assert!(app.screen().shows("Folder sync"));
    let others = || -> Vec<_> {
        let profile = session.profile().unwrap().unwrap();
        profile.others.into_iter().map(|d| d.name).collect()
    };
    app.press("Remove guest-1").unwrap();
    assert_eq!(others(), ["guest-1", "guest-2"]);
    app.on_dialog(|_| DialogAnswer::Press("Remove device".into()));
    app.press("Remove guest-1").unwrap();
    app.wait_for_gone("guest-1", Duration::from_secs(3))
        .unwrap();
    assert_eq!(others(), ["guest-2"]);
    assert!(app.screen().shows("guest-2"));
    // Changing settings interrupts sync, but does not end it.
    app.wait_for("Looking for devices").unwrap();
    // The app shows the real path, but the temporary one can hold links or short Windows names.
    let profile = session.profile().unwrap().unwrap();
    let moved = profile.folder.with_file_name("moved");
    fs::create_dir(&moved).unwrap();
    fs::write(moved.join("extra"), "new").unwrap();
    app.on_open_dialog(vec![moved.clone()]).unwrap();
    app.on_dialog(|_| DialogAnswer::Press("Change folder".into()));
    app.press("Change folder").unwrap();
    app.wait_for(moved.to_str().unwrap()).unwrap();
    wait_until(&session, |status| status == Status::Waiting);
    let guest = dir.path().join("guest-2");
    visit(&guest, port(&session));
    for folder in [&moved, &guest] {
        assert_eq!(fs::read_to_string(folder.join("notes")).unwrap(), "shared");
        assert_eq!(fs::read_to_string(folder.join("extra")).unwrap(), "new");
    }
    assert!(folder.join("notes").exists() && !folder.join("extra").exists());
    assert_eq!(others(), ["guest-2"]);
    // Two edits of a file leave a choice to the user.
    fs::write(moved.join("notes"), "host edit").unwrap();
    fs::write(guest.join("notes"), "guest edit").unwrap();
    visit(&guest, port(&session));
    app.wait_for("Choose a version").unwrap();
    app.press("Choose a version of notes").unwrap();
    app.wait_for("Which version do you want?").unwrap();
    app.press("Keep: From guest-2").unwrap();
    app.wait_for("Chose a version of notes").unwrap();
    assert!(!app.screen().shows("Which version do you want?"));
    assert!(!app.screen().shows("Choose a version"));
    assert_eq!(
        fs::read_to_string(moved.join("notes")).unwrap(),
        "guest edit"
    );
    wait_until(&session, |status| status == Status::Waiting);
    visit(&guest, port(&session));
    for folder in [&moved, &guest] {
        let files = fs::read_dir(folder).unwrap().count();
        assert_eq!(files, 4, "notes, extra, video and .lansync-work");
        assert_eq!(
            fs::read_to_string(folder.join("notes")).unwrap(),
            "guest edit"
        );
    }
    app.on_dialog(|_| DialogAnswer::Press("Unpair".into()));
    app.press("Unpair this device").unwrap();
    app.wait_for("Pair a device").unwrap();
    // The former folder stays selected.
    assert!(app.screen().shows(moved.to_str().unwrap()));
    app.press("Enter pairing code").unwrap();
    app.type_text("id:entry", "wrong").unwrap();
    app.press("role:button[Join]").unwrap();
    app.wait_for("text:Expected the 26 letters and digits of the invitation")
        .unwrap();
    assert_eq!(app.screen().input_text("id:entry").unwrap(), Some("wrong"));
    app.clear("id:entry").unwrap();
    app.type_text("id:entry", &code).unwrap();
    app.press("role:button[Join]").unwrap();
    app.wait_for("Pause sync").unwrap();
    app.press("Pause sync").unwrap();
    app.wait_for("Start sync").unwrap();
    // New settings do not end a pause.
    for (typed, saved) in [
        ("999.1.1.1:1", None),
        ("127.0.0.1", Some("127.0.0.1:43174")),
        ("127.0.0.1:1", Some("127.0.0.1:1")),
    ] {
        // Sync can pause before the app is done with starting it.
        app.wait_until("ready", Duration::from_secs(3), |screen| {
            screen.enabled("Connection") == Ok(true)
        })
        .unwrap();
        app.press("Connection").unwrap();
        app.clear("id:entry").unwrap();
        app.type_text("id:entry", typed).unwrap();
        app.press("Save").unwrap();
        if saved.is_none() {
            app.wait_for("Enter an IPv4 address such as 192.168.1.20")
                .unwrap();
            app.press("Cancel").unwrap();
        }
        app.wait_for_gone("id:entry", Duration::from_secs(3))
            .unwrap();
        let address = session.profile().unwrap().unwrap().address;
        assert_eq!(address.map(|a| a.to_string()).as_deref(), saved);
    }
    assert_eq!(session.live().status, Status::Paused);
    // Nothing answers at the saved address.
    app.press("Start sync").unwrap();
    app.wait_for("Waiting to reconnect").unwrap();
    app.wait_for(
        "The other device does not accept connections; start sync there. LANSync keeps trying.",
    )
    .unwrap();
    assert!(app.screen().enabled("Connection").unwrap());
    app.press("Pause sync").unwrap();
    app.wait_for("Start sync").unwrap();
    // A failed start explains itself without a trip to the recent activity.
    let marker = dir.path().join("marker");
    fs::rename(moved.join(".lansync-work"), &marker).unwrap();
    app.press("Start sync").unwrap();
    app.wait_for("Sync folder marker is missing; check the mount or folder path")
        .unwrap();
    assert!(app.screen().shows("Sync stopped"));
    // Other errors can be dismissed without reloading the profile.
    let lock = Store::open(&dir.path().join("profile")).unwrap();
    app.press("Unpair this device").unwrap();
    app.wait_for("Dismiss").unwrap();
    app.press("Dismiss").unwrap();
    assert!(!app.screen().shows("Dismiss"));
    drop(lock);
    fs::rename(&marker, moved.join(".lansync-work")).unwrap();
    app.press_window_close("main").unwrap();
    assert!(app.quit());
    // Closing the window ends sync properly.
    let mut app = open();
    app.wait_for("Waiting to reconnect").unwrap();
    app.press_window_close("main").unwrap();
    assert!(app.quit());
    drop(app);
    assert_eq!(session.live().status, Status::Paused);
    // Opening the app starts sync, unless the user paused it before.
    for paused in [false, true] {
        let mut app = open();
        if paused {
            app.wait_for("Start sync").unwrap();
            assert_eq!(session.live().status, Status::Paused);
        } else {
            app.wait_for("Waiting to reconnect").unwrap();
            app.press("Pause sync").unwrap();
            app.wait_for("Start sync").unwrap();
        }
        app.press_window_close("main").unwrap();
        assert!(app.quit());
    }
}

fn wait_until(session: &Session, status: impl Fn(Status) -> bool) -> Status {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = session.live().status;
        if status(now) {
            return now;
        }
        assert!(Instant::now() < deadline, "still {now:?}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_run_can_stop_at_any_time_and_start_again() {
    let dir = tempdir().unwrap();
    let session = Session::new(dir.path().join("state"));
    let folder = dir.path().join("sync");
    session
        .change(|store| store.invite(&folder, "first"))
        .unwrap();
    // The platform can call `run` after the user already paused, or without a start.
    session.begin().unwrap();
    assert!(session.begin().is_err());
    session.stop();
    session.run(|_, _| panic!("ran"));
    assert_eq!(session.live().status, Status::Paused);
    for _ in 0..3 {
        session.begin().unwrap();
        let worker = {
            let session = session.clone();
            thread::spawn(move || session.run(|_, _| ()))
        };
        wait_until(&session, |status| status == Status::Waiting);
        // Someone who connects and stays silent must not delay the stop.
        let _silent = std::net::TcpStream::connect(("127.0.0.1", port(&session))).unwrap();
        thread::sleep(Duration::from_millis(50));
        let stopped = Instant::now();
        session.stop();
        assert_eq!(session.live().status, Status::Stopping);
        worker.join().unwrap();
        assert!(stopped.elapsed() < Duration::from_secs(1));
        assert_eq!(session.live().status, Status::Paused);
    }
    // A change waits for the end of the run, which would lock the profile.
    session.begin().unwrap();
    let worker = {
        let session = session.clone();
        thread::spawn(move || session.run(|_, _| ()))
    };
    wait_until(&session, |status| status == Status::Waiting);
    session
        .change(|store| store.add_device().map(drop))
        .unwrap();
    worker.join().unwrap();
    assert!(!session.paused());
    session.pause().unwrap();
    assert!(session.paused());
    session.unpair().unwrap();
    assert!(!session.paused());
}
