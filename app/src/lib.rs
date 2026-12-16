//! Shared Rust root and sync controller for the Linux and Android hosts.
#[cfg(target_os = "android")]
mod android;
mod artwork;
mod dashboard;
mod session;
mod supervisor;
mod ui;

use anyhow::Context;
use nsh_core::{
    element::{Root, desktop::window},
    prelude::*,
};
pub use session::{Action, Session};
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
pub use supervisor::{Live, Status};

static SESSION: OnceLock<Arc<Session>> = OnceLock::new();

#[cfg(target_os = "linux")]
pub fn desktop_session(state: Option<PathBuf>) -> anyhow::Result<Arc<Session>> {
    use std::env;
    let home = PathBuf::from(env::var_os("HOME").context("HOME is unset")?);
    let here = env::current_exe()?
        .parent()
        .context("Missing executable directory")?
        .to_owned();
    let engine = env::var_os("LANSYNC_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let packaged = here.join("bin/lansync");
            if packaged.is_file() {
                packaged
            } else {
                here.join("lansync")
            }
        });
    let state = state.unwrap_or_else(|| {
        env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"))
            .join("lansync")
    });
    Ok(SESSION
        .get_or_init(|| Session::new(engine, state, None))
        .clone())
}

#[native_module("lansync/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

pub fn root() -> Root {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../nsh.json")).expect("nsh.json");
    Root::of::<App>()
        .app_id("net.lansync.app")
        .capabilities_json(&manifest["capabilities"].to_string())
        .tokens(
            nsh_base::Theme::from_json(include_str!("../assets/theme.json"))
                .expect("theme.json")
                .into_tokens(),
        )
}

#[component]
pub fn App() -> impl IntoElement {
    window()
        .id("main")
        .title("LANSync")
        .default_size(Size::new(px(880.0), px(700.0)))
        .content(|| {
            #[cfg(target_os = "linux")]
            let session = desktop_session(None);
            #[cfg(target_os = "android")]
            let session = SESSION
                .get()
                .cloned()
                .context("Android has not initialized the sync profile");
            match session {
                Ok(session) => dashboard::screen(session).into_element(),
                Err(error) => text(error.to_string()).into_element(),
            }
        })
}

#[cfg(test)]
mod tests;
