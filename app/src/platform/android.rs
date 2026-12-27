//! Folders, clipboard and background work on Android, through `Platform.java`
//! and `SyncService.java`.
use crate::{
    SESSION,
    session::{Session, Status},
};
use anyhow::{Context, Error, Result, anyhow};
use nsh::{
    activity::{ActivityError, ActivityResult, RESULT_OK, start_for_result},
    jni::{
        self, JNIEnv,
        objects::{GlobalRef, JClass, JObject, JString, JValue},
    },
    permissions,
};
use nsh_base::alert_dialog;
use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

const STRING: &str = "Ljava/lang/String;";
const INTENT: &str = "Landroid/content/Intent;";

enum Argument<'a> {
    None,
    Text(&'a str),
    Intent(&'a GlobalRef),
}

// Calls `static <returns> <method>(Context[, String or Intent])` of Platform.java.
fn call(method: &str, argument: Argument, returns: &str) -> Result<Option<GlobalRef>> {
    let called = nsh::with_env(|env| {
        // SAFETY: nsh keeps the application context for the life of the process.
        let context = unsafe { JObject::from_raw(ndk_context::android_context().context().cast()) };
        // Threads that Java did not start only find the system's classes by name.
        let loader = env
            .call_method(&context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
            .l()?;
        let name = env.new_string("net.lansync.app.Platform")?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&name)],
            )?
            .l()?;
        let text;
        let (kind, value) = match argument {
            Argument::None => ("", None),
            Argument::Text(value) => {
                text = env.new_string(value)?;
                (STRING, Some(&*text))
            }
            Argument::Intent(intent) => (INTENT, Some(intent.as_obj())),
        };
        let arguments: Vec<_> = [Some(&context), value]
            .into_iter()
            .flatten()
            .map(JValue::Object)
            .collect();
        let signature = format!("(Landroid/content/Context;{kind}){returns}");
        match env.call_static_method(JClass::from(class), method, signature, &arguments) {
            Err(jni::errors::Error::JavaException) => {
                let exception = env.exception_occurred()?;
                env.exception_clear()?;
                let message = env
                    .call_method(&exception, "getMessage", "()Ljava/lang/String;", &[])?
                    .l()?;
                Ok(Err(read_string(env, message)?))
            }
            Ok(jni::objects::JValueGen::Object(object)) if !object.is_null() => {
                Ok(Ok(Some(env.new_global_ref(object)?)))
            }
            other => other.map(|_| Ok(None)),
        }
    });
    called
        .with_context(|| format!("calling Android's {method}"))?
        .map_err(Error::msg)
}

fn read_string(env: &mut JNIEnv, string: JObject) -> jni::errors::Result<String> {
    if string.is_null() {
        return Ok("Android refused the request".into());
    }
    Ok(env.get_string(&JString::from(string))?.into())
}

fn call_for_text(method: &str, argument: Argument) -> Result<String> {
    let text = call(method, argument, STRING)?.context("missing Android text")?;
    Ok(nsh::with_env(|env| {
        let text = env.new_local_ref(&text)?;
        read_string(env, text)
    })?)
}

fn call_for_path(method: &str, argument: Argument) -> Result<PathBuf> {
    call_for_text(method, argument).map(PathBuf::from)
}

/// Boxed, as the future's own type names the lifetime of the JNI environment.
type Answer = Pin<Box<dyn Future<Output = Result<ActivityResult, ActivityError>> + Send>>;

async fn open(intent: GlobalRef) -> Result<ActivityResult> {
    let started =
        nsh::with_env(|env| Ok(Box::pin(start_for_result(env, intent.as_obj())) as Answer))?;
    started.await.map_err(|e| anyhow!(e))
}

pub fn state() -> Result<PathBuf> {
    call_for_path("state", Argument::None)
}

pub fn device_name() -> String {
    call_for_text("deviceName", Argument::None).unwrap_or_else(|_| "Android device".into())
}

/// The app's own folder, which needs no permission and shows in Android's file picker.
pub fn default_folder() -> PathBuf {
    call_for_path("folderPath", Argument::None).unwrap_or_default()
}

pub fn describe(folder: &Path) -> String {
    if folder == default_folder() {
        "LANSync files, also available in Android’s file picker.".into()
    } else {
        folder.display().to_string()
    }
}

pub async fn choose_folder() -> Result<Option<PathBuf>> {
    let choice = alert_dialog()
        .title("Sync folder")
        .action_sheet()
        .action("default", "LANSync files")
        .action("shared", "Choose a shared folder")
        .cancel("cancel", "Cancel")
        .show()
        .await
        .map_err(Error::msg)?;
    match choice.action.as_deref() {
        Some("default") => return Ok(Some(default_folder())),
        Some("shared") => (),
        _ => return Ok(None),
    }
    if let Some(settings) = call("accessSettings", Argument::None, INTENT)? {
        let answer = alert_dialog()
            .title("Access a shared folder")
            .description("Android requires All files access to update the shared folder you choose. LANSync files needs no storage permission.")
            .cancel("cancel", "Cancel")
            .action("settings", "Open settings")
            .show()
            .await
            .map_err(Error::msg)?;
        if answer.action.as_deref() != Some("settings") {
            return Ok(None);
        }
        open(settings).await?;
        if call("accessSettings", Argument::None, INTENT)?.is_some() {
            return Ok(None);
        }
    }
    let picker = call("pickFolder", Argument::None, INTENT)?.context("missing folder picker")?;
    match open(picker).await? {
        ActivityResult {
            code: RESULT_OK,
            data: Some(picked),
            ..
        } => call_for_path("pickedFolder", Argument::Intent(&picked)).map(Some),
        _ => Ok(None),
    }
}

pub async fn browse(folder: PathBuf) -> Result<()> {
    let folder = folder.to_string_lossy();
    let intent = call("browse", Argument::Text(&folder), INTENT)?.context("missing file app")?;
    open(intent).await.map(drop)
}

pub async fn open_file(file: PathBuf) -> Result<()> {
    let file = file.to_string_lossy();
    let intent = call("openFile", Argument::Text(&file), INTENT)?.context("missing viewer")?;
    open(intent).await.map(drop)
}

pub async fn copy_code(code: String) -> Result<()> {
    call("copyCode", Argument::Text(&code), "V").map(drop)
}

/// Syncs in a foreground service, which outlives the window.
pub async fn start(session: Arc<Session>) -> Result<()> {
    // The service runs with or without permission to show its notification.
    let _ = permissions::request(&["android.permission.POST_NOTIFICATIONS"]).await;
    session.begin()?;
    if let Err(error) = call("startSync", Argument::None, "V") {
        session.stop();
        return Err(error);
    }
    Ok(())
}

/// Runs the sync that `start` announced, on a thread of the service.
#[unsafe(no_mangle)]
extern "system" fn Java_net_lansync_app_SyncService_sync(env: JNIEnv, service: JObject) {
    let Some(session) = SESSION.get() else {
        return;
    };
    let Ok(service) = env.new_global_ref(service) else {
        return;
    };
    session.run(move |status, busy| {
        let _ = nsh::with_env(|env| {
            let (text, percent) = match status {
                Status::Syncing(progress) => (progress.to_string(), progress.percent() as i32),
                _ => (status.label().to_owned(), -1),
            };
            let text = env.new_string(text)?;
            env.call_method(
                &service,
                "show",
                "(Ljava/lang/String;IZ)V",
                &[
                    JValue::Object(&text),
                    JValue::Int(percent),
                    JValue::Bool(busy.into()),
                ],
            )?;
            Ok(())
        });
    });
}

/// The user paused sync in the notification.
#[unsafe(no_mangle)]
extern "system" fn Java_net_lansync_app_SyncService_pause(_: JNIEnv, _: JClass) {
    if let Some(session) = SESSION.get() {
        // Sync stops even if the next start of the app will not know of the pause.
        let _ = session.pause();
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_net_lansync_app_SyncService_stop(_: JNIEnv, _: JClass) {
    if let Some(session) = SESSION.get() {
        session.stop();
    }
}
