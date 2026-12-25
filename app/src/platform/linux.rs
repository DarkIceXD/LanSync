//! Folders, clipboard and background work on the desktop.
use crate::session::Session;
use anyhow::{Error, Result, ensure};
use nsh_core::element::{ClipboardWrite, file_dialog, open_path, set_clipboard_text};
use std::{
    env,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

/// The profile that the command line uses too.
pub fn state() -> Result<PathBuf> {
    lansync::default_state()
}

pub fn device_name() -> String {
    lansync::host_name()
}

pub fn default_folder() -> PathBuf {
    PathBuf::from(env::var_os("HOME").unwrap_or_default()).join("Sync")
}

pub fn describe(folder: &Path) -> String {
    folder.display().to_string()
}

pub async fn choose_folder() -> Result<Option<PathBuf>> {
    file_dialog()
        .title("Choose sync folder")
        .open_folder()
        .await
        .map_err(Error::msg)
}

pub async fn browse(folder: PathBuf) -> Result<()> {
    open_path(folder).await.map_err(Error::msg)
}

pub async fn open_file(file: PathBuf) -> Result<()> {
    open_path(file).await.map_err(Error::msg)
}

pub async fn copy_code(code: String) -> Result<()> {
    ensure!(
        set_clipboard_text(code).await != ClipboardWrite::Failed,
        "could not copy the pairing code"
    );
    Ok(())
}

/// Syncs until the app closes. Every committed file is durable, so that needs no cleanup.
pub async fn start(session: Arc<Session>) -> Result<()> {
    session.begin()?;
    thread::spawn(move || session.run(|_| ()));
    Ok(())
}
