//! Exercise the real screen against temporary CLI profiles.
use super::*;
use nsh_core::platform::{Idiom, Os};
use nsh_engine::EngineConfig;
use nsh_testing::{DialogAnswer, Headless};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::Mutex,
    time::Duration,
};
use tempfile::tempdir;

fn engine() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        // Cargo runs this crate independently of the command-line package.
        let target = std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .to_owned();
        assert!(
            Command::new("cargo")
                .args(["build", "--locked", "--bin", "lansync", "--target-dir"])
                .arg(&target)
                .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
                .status()
                .unwrap()
                .success()
        );
        target.join("debug/lansync")
    })
    .clone()
}

#[test]
fn desktop_pairing_sync_and_window_lifecycle() {
    let dir = tempdir().unwrap();
    let folder = dir.path().join("sync");
    let session = Session::new(engine(), dir.path().join("profile"), None);
    assert!(SESSION.set(session.clone()).is_ok());
    let mut config = EngineConfig::new(root());
    config.environment.os = Os::Linux;
    config.environment.idiom = Idiom::Desktop;
    config.viewport = Size::new(px(680.0), px(1100.0));
    let mut app = Headless::start(config).unwrap();
    app.wait_for("Pair a device").unwrap();
    assert_eq!(app.window_ids().unwrap(), ["main"]);
    app.send_host_event("folder", serde_json::json!(folder))
        .unwrap();
    app.press("Create invitation").unwrap();
    app.wait_for("Copy code").unwrap();
    let code = session.profile().unwrap().unwrap().invitation.unwrap();
    assert!(app.screen().shows(&code));
    app.press("Copy code").unwrap();
    app.wait_for("Code copied").unwrap();
    assert_eq!(app.screen().clipboard(), Some(code.as_str()));
    // Pair real child processes. A committed pin must refresh the invitation
    // and device count without depending on the wording of a diagnostic.
    for count in 1..=2 {
        let invitation = session.profile().unwrap().unwrap().invitation.unwrap();
        if count == 2 {
            assert_ne!(invitation, code);
        }
        let guest = dir.path().join(format!("guest-{count}"));
        let mut cli = Command::new(engine());
        cli.arg("--state").arg(guest.with_extension("state"));
        let mut join = cli
            .arg("join")
            .arg(&guest)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(join.stdin.take().unwrap(), "{invitation}").unwrap();
        assert!(join.wait().unwrap().success());
        app.press("Start sync").unwrap();
        app.wait_for("Waiting for peer").unwrap();
        let Status::Listening { port } = session.live().status else {
            panic!("expected a listener")
        };
        let result = Command::new(engine())
            .arg("--state")
            .arg(guest.with_extension("state"))
            .args(["run", "--once", "--connect", &format!("127.0.0.1:{port}")])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        app.wait_for("Peer synced").unwrap();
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
    app.on_dialog(|_| DialogAnswer::Press("Set up again".into()));
    app.press("Change folder or pairing").unwrap();
    app.wait_for("Pair a device").unwrap();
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
    app.press("Connection").unwrap();
    app.type_text("id:entry", "999.1.1.1:1").unwrap();
    app.press("Save").unwrap();
    app.wait_for("Enter an IPv4 address such as 192.168.1.20, or leave the field blank.")
        .unwrap();
    app.clear("id:entry").unwrap();
    app.type_text("id:entry", "127.0.0.1").unwrap();
    app.press("Save").unwrap();
    app.wait_for_gone("id:entry", Duration::from_secs(3))
        .unwrap();
    assert_eq!(session.address().unwrap(), "127.0.0.1:43174");
    app.press("Connection").unwrap();
    app.clear("id:entry").unwrap();
    app.type_text("id:entry", "127.0.0.1:1").unwrap();
    app.press("Save").unwrap();
    app.wait_for_gone("id:entry", Duration::from_secs(3))
        .unwrap();
    assert_eq!(session.address().unwrap(), "127.0.0.1:1");
    app.press("Start sync").unwrap();
    app.wait_for("Pause sync").unwrap();
    assert!(!app.screen().enabled("Connection").unwrap());
    app.press("Pause sync").unwrap();
    app.wait_for("Start sync").unwrap();
    // A failed start explains itself without a trip to the activity log.
    let guest = session.profile().unwrap().unwrap().folder;
    std::fs::rename(guest.join(".lansync-work"), dir.path().join("marker")).unwrap();
    app.press("Start sync").unwrap();
    app.wait_for("Sync folder marker is missing; check the mount or folder path")
        .unwrap();
    assert!(app.screen().shows("Sync stopped"));
    // Host errors can be dismissed without reloading the profile.
    app.send_host_event(
        "error",
        serde_json::json!("No installed app can open this file."),
    )
    .unwrap();
    app.wait_for("Dismiss").unwrap();
    app.press("Dismiss").unwrap();
    assert!(!app.screen().shows("No installed app can open this file."));
    app.press_window_close("main").unwrap();
    assert!(app.quit());
}

#[derive(Clone, Debug, PartialEq, Props)]
struct PhoneProps {
    directory: Prop<SharedString>,
    binary: Prop<SharedString>,
}

#[component]
fn Phone(props: PhoneProps) -> impl IntoElement {
    let dir = PathBuf::from(props.directory.get().as_str());
    dashboard::screen(Session::new(
        PathBuf::from(props.binary.get().as_str()),
        dir.join("profile"),
        Some(dir.join("Sync")),
    ))
}

#[test]
fn shared_folder_requires_confirmation_before_opening_android_settings() {
    let dir = tempdir().unwrap();
    let directory = dir.path().display().to_string();
    let binary = engine().display().to_string();
    let root = Root::new::<Phone>(move || PhoneProps {
        directory: Prop::new(directory.clone().into()),
        binary: Prop::new(binary.clone().into()),
    })
    .capabilities_json(r#"{"host":["android"]}"#);
    let mut config = EngineConfig::new(root);
    config.environment.os = Os::Android;
    config.viewport = Size::new(px(360.0), px(720.0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let record = calls.clone();
    config.host.handle("android", move |call| {
        let op = call.data()["op"].as_str().unwrap();
        let choosing = op == "choose";
        record.lock().unwrap().push(op.to_owned());
        call.resolve(if choosing {
            "needs-folder-access".into()
        } else {
            serde_json::Value::Null
        });
    });
    let mut app = Headless::start(config).unwrap();
    app.wait_for("Choose folder").unwrap();
    for answer in ["Cancel", "Open settings"] {
        app.on_dialog(move |d| {
            DialogAnswer::Press(if d.title.as_deref() == Some("Sync folder") {
                "Choose a shared folder".into()
            } else {
                answer.into()
            })
        });
        app.press("Choose folder").unwrap();
    }
    app.on_dialog(|_| DialogAnswer::Press("LANSync files".into()));
    app.press("Choose folder").unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        ["choose", "choose", "folder-settings", "select-folder"],
        "screen {:?}, dialogs {:?}",
        app.screen().texts(),
        app.screen().dialogs()
    );
}
