use lansync_ui::{Action, Session, Status};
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
  profile) echo '{"role":"Guest","folder":"/sync","paired":true}' ;;
  run)
    shift 3
    echo "$*" > "$0.args"
    echo 'This diagnostic can be reworded.' >&2
    echo '{"version":1,"event":"peer_pinned","device":"test"}'
    echo '{"version":1,"event":"round_completed","conflicts":0}'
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
    session.action(Action::Start).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while session.live().status != (Status::Synced { conflicts: 0 }) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let live = session.live();
    assert!(live.status.running());
    assert_eq!(live.profile_revision, 1);
    assert_eq!(live.status, Status::Synced { conflicts: 0 });
    assert_eq!(
        fs::read_to_string(dir.join("engine.args")).unwrap().trim(),
        "--events=jsonl --connect 127.0.0.1:12345"
    );
    assert!(session.action(Action::Unpair).is_err());
    session.action(Action::Pause).unwrap();
    assert!(!session.live().status.running());
    session.action(Action::Start).unwrap();
    session.close().unwrap();
    assert_eq!(session.live().status, Status::Paused);
    assert!(session.action(Action::Start).is_err());
}

#[test]
fn unexpected_exit_keeps_diagnostics_and_permits_restart() {
    let dir = tempfile::tempdir().unwrap();
    let engine = dir.path().join("engine");
    fs::write(
        &engine,
        r#"#!/bin/sh
case "$3" in
  profile) echo '{"role":"Host","folder":"/sync","paired":true}' ;;
  run)
    echo 'Sync complete. Conflicts 0' >&2
    echo 'lansync: connection failed' >&2
    exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o700)).unwrap();
    let session = Session::new(engine, dir.path().to_owned(), None);
    for _ in 0..2 {
        session.action(Action::Start).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.live().status.running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let live = session.live();
        assert_eq!(live.status, Status::Failed);
        assert!(live.activity.contains("connection failed"));
        assert_eq!(live.failure, "Connection failed");
        assert!(live.last_sync.is_empty());
    }
}
