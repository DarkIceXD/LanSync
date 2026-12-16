//! Android owns permissions, the service lifetime and its notification.
use super::{Action, Live, SESSION, Session, Status};
use anyhow::{Context, Result};
use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::jstring,
};
use nsh_core::prelude::Signal;
use std::sync::Mutex;

nsh::main!(crate::root());

// The service can be starting or stopping while its child has no PID.
// Keep the last failure for the next window, even while the app is backgrounded.
static SERVICE: Mutex<(Option<Status>, Option<String>)> = Mutex::new((None, None));

pub(crate) fn display_live(mut live: Live, error: Signal<String>) -> Live {
    let mut service = SERVICE.lock().unwrap();
    if let Some(message) = service.1.take() {
        error.set(message);
    }
    if !live.status.running()
        && let Some(status) = service.0
    {
        live.status = status;
    }
    live
}

fn native<T: Default>(mut env: JNIEnv, f: impl FnOnce(&mut JNIEnv) -> Result<T>) -> T {
    match f(&mut env) {
        Ok(value) => value,
        Err(e) => {
            let _ = env.throw_new("java/io/IOException", format!("{e:#}"));
            T::default()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_net_lansync_app_Engine_initialize(
    env: JNIEnv,
    _: JClass,
    engine: JString,
    state: JString,
    folder: JString,
    legacy_address: JString,
) {
    native(env, |env| {
        let engine: String = env.get_string(&engine)?.into();
        let state: String = env.get_string(&state)?.into();
        let folder: String = env.get_string(&folder)?.into();
        let legacy: String = env.get_string(&legacy_address)?.into();
        let session =
            SESSION.get_or_init(|| Session::new(engine.into(), state.into(), Some(folder.into())));
        if !legacy.is_empty() && session.address()?.is_empty() {
            session.set_address(&legacy)?;
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_net_lansync_app_Engine_setRunning(
    env: JNIEnv,
    _: JClass,
    running: jni::sys::jboolean,
) {
    native(env, |_| {
        let session = SESSION.get().context("LANSync has not initialized")?;
        session.action(if running != 0 {
            Action::Start
        } else {
            Action::Pause
        })?;
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_net_lansync_app_Engine_nextStatus(
    env: JNIEnv,
    _: JClass,
    previous: JString,
) -> jstring {
    native(env, |env| {
        let previous: String = env.get_string(&previous)?.into();
        let session = SESSION.get().context("LANSync has not initialized")?;
        match session.supervisor.wait_for_status(&previous) {
            Some(status) => Ok(env.new_string(status)?.into_raw()),
            None => Ok(std::ptr::null_mut()),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_net_lansync_app_Engine_serviceState(
    env: JNIEnv,
    _: JClass,
    phase: jni::sys::jint,
    failure: JString,
) {
    native(env, |env| {
        let mut service = SERVICE.lock().unwrap();
        service.0 = match phase {
            0 => None,
            1 => Some(Status::Starting),
            2 => Some(Status::Stopping),
            _ => anyhow::bail!("Unknown service phase"),
        };
        if !failure.is_null() {
            service.1 = Some(env.get_string(&failure)?.into());
        }
        Ok(())
    });
}
