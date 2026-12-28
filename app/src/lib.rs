//! The LANSync app for Linux, Windows and Android.
mod activity;
mod artwork;
mod dashboard;
#[cfg_attr(target_os = "android", path = "platform/android.rs")]
#[cfg_attr(not(target_os = "android"), path = "platform/desktop.rs")]
mod platform;
mod session;
mod ui;

#[cfg(not(target_os = "android"))]
use nsh_core::element::desktop::on_app_quit;
use nsh_core::{element::desktop::window, prelude::*};
use session::Session;
use std::sync::{Arc, OnceLock};

// The window can close and reopen while Android keeps syncing.
static SESSION: OnceLock<Arc<Session>> = OnceLock::new();

#[native_module("lansync/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

#[component]
pub fn App() -> impl IntoElement {
    let session = match SESSION.get() {
        Some(session) => Ok(session.clone()),
        None => platform::state()
            .map(|state| SESSION.get_or_init(|| Session::new(state)).clone())
            .map_err(|e| session::sentence(&e)),
    };
    // Without this, the next run would read every file again if this one was
    // short. On Android, sync goes on without the window.
    #[cfg(not(target_os = "android"))]
    if let Ok(session) = session.clone() {
        on_app_quit(move || {
            // What a future does here is cut off after 200 ms.
            session.quit();
            async {}
        });
    }
    window()
        .id("main")
        .title("LANSync")
        .default_size(Size::new(px(880.0), px(700.0)))
        .content(move || match &session {
            Ok(session) => dashboard::screen(session.clone()).into_element(),
            Err(error) => text(error.clone()).into_element(),
        })
}

#[cfg(test)]
mod tests;
