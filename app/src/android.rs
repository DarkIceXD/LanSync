//! Android owns permissions, the service lifetime and its notification.
use super::{SESSION, Session, session::Live};
use anyhow::{Context, Result};
use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::jstring,
};
use nsh_core::prelude::Signal;
use std::{path::Path, sync::Mutex};

nsh::main!(crate::root());

// The service can be starting or stopping while its child has no PID.
// Keep the last failure for the next window, even while the app is backgrounded.
static SERVICE: Mutex<(String, Option<String>)> = Mutex::new((String::new(), None));

pub(crate) fn display_live(mut live: Live, error: Signal<String>) -> Live {
    let mut service = SERVICE.lock().unwrap();
    if let Some(message) = service.1.take() {
        error.set(message);
    }
    if !live.running && !service.0.is_empty() {
        live.running = true;
        live.status.clone_from(&service.0);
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
        session.action(
            if running != 0 { "start" } else { "pause" },
            "",
            Path::new(""),
        )?;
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
        match session.wait_for_status(&previous) {
            Some(status) => Ok(env.new_string(status)?.into_raw()),
            None => Ok(std::ptr::null_mut()),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_net_lansync_app_Engine_serviceState(
    env: JNIEnv,
    _: JClass,
    phase: JString,
    failure: JString,
) {
    native(env, |env| {
        let mut service = SERVICE.lock().unwrap();
        service.0 = env.get_string(&phase)?.into();
        if !failure.is_null() {
            service.1 = Some(env.get_string(&failure)?.into());
        }
        Ok(())
    });
}
