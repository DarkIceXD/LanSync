//! Exercise the real screen against temporary CLI profiles.
use super::*;
use nsh_core::platform::{Idiom, Os};
use nsh_engine::EngineConfig;
use nsh_testing::{DialogAnswer, Headless};
use std::{process::Command, sync::Mutex, time::Duration};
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
fn desktop_pairing_rules_sync_and_window_lifecycle() {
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
    // The engine persists the pin before reporting it on the live stream.
    let config_file = dir.path().join("profile/config.json");
    let pair_guest = |slot: Option<usize>, key: u8| {
        let mut profile: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_file).unwrap()).unwrap();
        let pairing = match slot {
            Some(i) => &mut profile["additional"][i],
            None => &mut profile,
        };
        pairing["peer"] = serde_json::json!(vec![key; 32]);
        std::fs::write(&config_file, serde_json::to_vec(&profile).unwrap()).unwrap();
        session.report("Paired with device test.");
    };
    pair_guest(None, 1);
    app.wait_for("Add device").unwrap();
    app.press("Add device").unwrap();
    app.wait_for("Copy code").unwrap();
    assert_ne!(
        session.profile().unwrap().unwrap().invitation.as_deref(),
        Some(code.as_str())
    );
    pair_guest(Some(0), 2);
    session.report("Sync complete. Conflicts 0");
    app.wait_for("Peer synced").unwrap();
    app.wait_for(&format!(
        "2 paired devices · Last sync {}",
        session.live().last_sync
    ))
    .unwrap();
    app.on_dialog(|_| DialogAnswer::Press("Cancel".into()));
    app.press("Change folder or pairing").unwrap();
    assert!(app.screen().shows("Folder sync"));
    app.on_dialog(|_| DialogAnswer::Press("Set up again".into()));
    app.press("Change folder or pairing").unwrap();
    app.wait_for("Pair a device").unwrap();
    app.press("Enter pairing code").unwrap();
    app.type_text("id:entry", "wrong").unwrap();
    app.press("role:button[Join]").unwrap();
    app.wait_for("text:lansync: expected the 26 letters and digits of the invitation")
        .unwrap();
    assert_eq!(app.screen().input_text("id:entry").unwrap(), Some("wrong"));
    app.clear("id:entry").unwrap();
    app.type_text("id:entry", &code).unwrap();
    app.press("role:button[Join]").unwrap();
    app.wait_for("Connection").unwrap();
    app.press("Connection").unwrap();
    app.type_text("id:entry", "999.1.1.1:1").unwrap();
    app.press("Save").unwrap();
    app.wait_for("Enter an IPv4 address and port, or leave the field blank.")
        .unwrap();
    app.clear("id:entry").unwrap();
    app.type_text("id:entry", "127.0.0.1:1").unwrap();
    app.press("Save").unwrap();
    app.wait_for_gone("id:entry", Duration::from_secs(3))
        .unwrap();
    assert_eq!(session.address().unwrap(), "127.0.0.1:1");
    app.press("Manage push rules").unwrap();
    app.type_text("id:entry", "Outbox/**").unwrap();
    app.press("Add rule").unwrap();
    app.wait_for("Remove Outbox/**").unwrap();
    app.on_dialog(|_| DialogAnswer::Press("Remove".into()));
    app.press("Remove Outbox/**").unwrap();
    app.wait_for_gone("Remove Outbox/**", Duration::from_secs(3))
        .unwrap();
    app.press("Done").unwrap();
    app.press("Start sync").unwrap();
    app.wait_for("Pause sync").unwrap();
    assert!(!app.screen().enabled("Manage push rules").unwrap());
    app.press("Pause sync").unwrap();
    app.wait_for("Start sync").unwrap();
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
