use lansync_ui::Session;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    thread,
    time::{Duration, Instant},
};

#[test]
fn existing_guest_settings_and_process_lifecycle() {
    // Exercise the real child pipes and process signals with a deterministic report stream.
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let engine = dir.join("engine");
    fs::write(
        &engine,
        r#"#!/bin/sh
case "$3" in
  profile) echo '{"role":"Guest","folder":"/sync","push":[]}' ;;
  run)
    shift 3
    echo "$*" > "$0.args"
    echo 'Paired with device test.' >&2
    echo 'Sync complete. Conflicts 0' >&2
    exec sleep 15 ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("desktop-address"), "127.0.0.1:12345").unwrap();
    let session = Session::new(engine, dir.into(), None);
    assert_eq!(session.address().unwrap(), "127.0.0.1:12345");
    session.action("start", "", dir).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while session.live().status != "Up to date" && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let live = session.live();
    assert!(live.running);
    assert_eq!(live.peers, 1);
    assert_eq!(live.status, "Up to date");
    assert_eq!(
        fs::read_to_string(dir.join("engine.args")).unwrap().trim(),
        "--report --connect 127.0.0.1:12345"
    );
    assert!(session.action("unpair", "", dir).is_err());
    session.action("pause", "", dir).unwrap();
    assert!(!session.live().running);
    session.action("start", "", dir).unwrap();
    session.close().unwrap();
    assert_eq!(session.live().status, "Paused");
    assert!(session.action("start", "", dir).is_err());
}
