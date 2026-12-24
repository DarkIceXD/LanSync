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

// Pairs one device with the running session and syncs it once.
fn sync_guest(folder: &Path, code: &str, port: u16) {
    let store = Store::open(&folder.with_extension("state")).unwrap();
    let name = folder.file_name().unwrap().to_str().unwrap();
    store.join(folder, name, code).unwrap();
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
    let live = session.live();
    let line = live.activity.iter().find(|line| line.contains("TCP port"));
    let digits = line.unwrap().rsplit(' ').next().unwrap();
    digits.trim_end_matches('.').parse().unwrap()
}

#[test]
fn desktop_pairing_sync_and_window_lifecycle() {
    let dir = tempdir().unwrap();
    let folder = dir.path().join("sync");
    let session = Session::new(dir.path().join("profile"));
    assert!(SESSION.set(session.clone()).is_ok());
    let invitation = || session.profile().unwrap().unwrap().invitation.unwrap();
    let mut config = EngineConfig::new(root());
    config.environment.os = Os::Linux;
    config.environment.idiom = Idiom::Desktop;
    config.viewport = Size::new(px(680.0), px(1100.0));
    let mut app = Headless::start(config).unwrap();
    app.wait_for("Pair a device").unwrap();
    assert_eq!(app.window_ids().unwrap(), ["main"]);
    app.on_open_dialog(vec![folder.clone()]).unwrap();
    app.press("Choose folder").unwrap();
    app.wait_for(folder.to_str().unwrap()).unwrap();
    app.press("Create invitation").unwrap();
    app.wait_for("Copy code").unwrap();
    let code = invitation();
    assert!(app.screen().shows(&code));
    app.press("Copy code").unwrap();
    app.wait_for("Code copied").unwrap();
    assert_eq!(app.screen().clipboard(), Some(code.as_str()));
    fs::write(folder.join("notes"), "shared").unwrap();
    // A committed pairing refreshes the invitation and device count.
    for count in 1..=2 {
        let invitation = invitation();
        assert_eq!(invitation == code, count == 1);
        app.press("Start sync").unwrap();
        app.wait_for("Waiting for peer").unwrap();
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
        app.wait_for("Peer synced").unwrap();
        assert!(!app.screen().matches("role:progressbar").unwrap());
        app.wait_for("Add device").unwrap();
        assert!(!app.screen().shows(&invitation));
        if count == 2 {
            app.wait_for(&format!(
                "2 paired devices · Last sync {}",
                session.live().last_sync
            ))
            .unwrap();
        }
        assert!(!app.screen().enabled("Change folder or pairing").unwrap());
        app.press("Pause sync").unwrap();
        app.wait_for("Start sync").unwrap();
        if count == 1 {
            app.press("Add device").unwrap();
            app.wait_for("Copy code").unwrap();
        }
    }
    app.on_dialog(|_| DialogAnswer::Press("Cancel".into()));
    app.press("Change folder or pairing").unwrap();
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
    app.on_dialog(|_| DialogAnswer::Press("Set up again".into()));
    app.press("Change folder or pairing").unwrap();
    app.wait_for("Pair a device").unwrap();
    // The former folder stays selected.
    assert!(app.screen().shows(folder.to_str().unwrap()));
    app.press("Enter pairing code").unwrap();
    app.type_text("id:entry", "wrong").unwrap();
    app.press("role:button[Join]").unwrap();
    app.wait_for("text:Expected the 26 letters and digits of the invitation")
        .unwrap();
    assert_eq!(app.screen().input_text("id:entry").unwrap(), Some("wrong"));
    app.clear("id:entry").unwrap();
    app.type_text("id:entry", &code).unwrap();
    app.press("role:button[Join]").unwrap();
    app.wait_for("Connection").unwrap();
    for (typed, saved) in [
        ("999.1.1.1:1", None),
        ("127.0.0.1", Some("127.0.0.1:43174")),
        ("127.0.0.1:1", Some("127.0.0.1:1")),
    ] {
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
    // Nothing answers at the saved address.
    app.press("Start sync").unwrap();
    app.wait_for("Waiting to reconnect").unwrap();
    assert!(!app.screen().enabled("Connection").unwrap());
    app.press("Pause sync").unwrap();
    app.wait_for("Start sync").unwrap();
    // A failed start explains itself without a trip to the activity log.
    fs::rename(folder.join(".lansync-work"), dir.path().join("marker")).unwrap();
    app.press("Start sync").unwrap();
    app.wait_for("Sync folder marker is missing; check the mount or folder path")
        .unwrap();
    assert!(app.screen().shows("Sync stopped"));
    // Other errors can be dismissed without reloading the profile.
    let lock = Store::open(&dir.path().join("profile")).unwrap();
    app.on_dialog(|_| DialogAnswer::Press("Set up again".into()));
    app.press("Change folder or pairing").unwrap();
    app.wait_for("Dismiss").unwrap();
    app.press("Dismiss").unwrap();
    assert!(!app.screen().shows("Dismiss"));
    drop(lock);
    app.press_window_close("main").unwrap();
    assert!(app.quit());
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
    session.run(|_| panic!("ran"));
    assert_eq!(session.live().status, Status::Paused);
    for _ in 0..3 {
        session.begin().unwrap();
        let worker = {
            let session = session.clone();
            thread::spawn(move || session.run(|_| ()))
        };
        wait_until(&session, |status| status == Status::Waiting);
        assert!(session.change(Store::unpair).is_err());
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
}
