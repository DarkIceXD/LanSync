mod views;
// The window owns the editor, asynchronous profile operations and live updates.
use crate::{
    Action, Live, Session, Status,
    ui::{
        self,
        ButtonStyle::{OnAccent, Primary, Secondary},
        Icon,
    },
};
use anyhow::{Result, anyhow, ensure};
use lansync_contract::{Profile, ProfileRole};
use nsh_base::{alert_dialog, dialog, theme};
use nsh_core::{
    element::{Owner, Stored, blocking, on_host_event, set_interval, stored},
    prelude::*,
};
use std::{future::Future, path::PathBuf, sync::Arc, time::Duration};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Editor {
    Join,
    Address,
}

impl Editor {
    fn title(self) -> &'static str {
        match self {
            Self::Join => "Enter pairing code",
            Self::Address => "Connection",
        }
    }
}

#[derive(Clone, Copy)]
struct Dashboard {
    owner: Owner,
    session: Stored<Arc<Session>>,
    folder: Signal<PathBuf>,
    profile: Signal<Option<Profile>>,
    address: Signal<String>,
    live: Signal<Live>,
    loaded: Signal<bool>,
    busy: Signal<bool>,
    error: Signal<String>,
    editor: Signal<Option<Editor>>,
    draft: Signal<String>,
    copied: Signal<bool>,
}

impl Dashboard {
    fn locked(self) -> bool {
        self.busy.get() || self.live.with(|v| v.status.running())
    }

    fn folder_path(self) -> PathBuf {
        self.profile
            .with(|p| p.as_ref().map(|p| p.folder.clone()))
            .unwrap_or_else(|| self.folder.get())
    }

    fn host(self) -> bool {
        self.profile
            .with(|p| p.as_ref().is_some_and(|p| p.role == ProfileRole::Creator))
    }

    fn invitation(self) -> String {
        self.profile
            .with(|p| p.as_ref().and_then(|p| p.invitation.clone()))
            .unwrap_or_default()
    }

    fn edit(self, mode: Option<Editor>) {
        self.error.set(String::new());
        self.draft.set(if mode == Some(Editor::Address) {
            self.address.get_untracked()
        } else {
            String::new()
        });
        self.editor.set(mode);
    }

    // A row, button or editor may disappear while its command is running.
    // The window owns completion, including unlocking the other controls.
    fn run(self, work: impl Future<Output = Result<()>> + 'static) {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(String::new());
        self.owner.run(|| {
            spawn(async move {
                if let Err(e) = work.await {
                    self.error.set(format!("{e:#}"));
                }
                self.busy.set(false);
            })
        });
    }

    async fn reload(self) -> Result<()> {
        let session = self.session.get();
        let (profile, address) =
            blocking(move || anyhow::Ok((session.profile()?, session.address()?))).await??;
        if self.profile.with_untracked(|p| {
            p.as_ref().and_then(|p| p.invitation.as_ref())
                != profile.as_ref().and_then(|p| p.invitation.as_ref())
        }) {
            self.copied.set(false);
        }
        self.profile.set(profile);
        self.address.set(address);
        self.loaded.set(true);
        Ok(())
    }

    async fn command(self, action: Action) -> Result<()> {
        let session = self.session.get();
        if let Some(previous) = blocking(move || session.action(action)).await?? {
            self.folder.set(previous.clone());
            if self.session.with(|s| s.app_folder.is_some()) {
                android_action("select-folder", &previous.to_string_lossy()).await?;
            }
        }
        self.reload().await
    }

    fn submit(self, mode: Editor) {
        if self.locked() {
            return;
        }
        let value = self.draft.get_untracked().trim().to_owned();
        if mode != Editor::Address && value.is_empty() {
            return;
        }
        self.run(async move {
            let action = match mode {
                Editor::Join => Action::Join {
                    folder: self.folder_path(),
                    code: value,
                },
                Editor::Address => Action::Address(value),
            };
            self.command(action).await?;
            self.edit(None);
            Ok(())
        });
    }

    async fn choose(self) -> Result<()> {
        if self.session.with(|s| s.app_folder.is_none()) {
            let paths = nsh_core::element::pick_paths(
                nsh_core::file_dialog::OpenDialog::folders().title("Choose sync folder"),
            )
            .await
            .map_err(anyhow::Error::msg)?;
            if let Some(path) = paths.and_then(|paths| paths.into_iter().next()) {
                self.folder.set(path);
            }
            return Ok(());
        }
        let choice = alert_dialog()
            .title("Sync folder")
            .action_sheet()
            .action("default", "LANSync files")
            .action("shared", "Choose a shared folder")
            .cancel("cancel", "Cancel")
            .show()
            .await
            .map_err(anyhow::Error::msg)?;
        let result = match choice.action.as_deref() {
            Some("default") => android_action("select-folder", "").await?,
            Some("shared") => android_action("choose", "").await?,
            _ => return Ok(()),
        };
        if result == "needs-folder-access" {
            let answer = alert_dialog()
                .title("Access a shared folder")
                .description("Android requires All files access to update the shared folder you choose. LANSync files needs no storage permission.")
                .cancel("cancel", "Cancel")
                .action("settings", "Open settings")
                .show().await.map_err(anyhow::Error::msg)?;
            if answer.action.as_deref() == Some("settings") {
                android_action("folder-settings", "").await?;
            }
        }
        Ok(())
    }

    fn folder_action(self) {
        self.run(async move {
            if self.profile.with_untracked(Option::is_none) {
                return self.choose().await;
            }
            let folder = self.folder_path();
            if self.session.with(|s| s.app_folder.is_some()) {
                android_action("browse", &folder.to_string_lossy()).await?;
            } else {
                nsh_core::element::open_path(folder)
                    .await
                    .map_err(|e| anyhow!(e))?;
            }
            Ok(())
        });
    }

    fn sync(self) {
        let running = self.live.with_untracked(|l| l.status.running());
        self.run(async move {
            if self.session.with(|s| s.app_folder.is_some()) {
                android_action(if running { "pause" } else { "start" }, "").await?;
            } else {
                self.command(if running {
                    Action::Pause
                } else {
                    Action::Start
                })
                .await?;
            }
            self.update_live();
            Ok(())
        });
    }

    fn update_live(self) {
        let live = self.session.with(|s| s.live());
        #[cfg(target_os = "android")]
        let live = crate::android::display_live(live, self.error);
        if self.live.with_untracked(|old| *old != live) {
            self.live.set(live);
        }
    }

    fn copy(self) {
        self.run(async move {
            let code = self.invitation();
            if self.session.with(|s| s.app_folder.is_some()) {
                android_action("copy", &code).await?;
            } else {
                ensure!(
                    nsh_core::element::set_clipboard_text(code).await
                        != nsh_core::element::ClipboardWrite::Failed,
                    "Could not copy the pairing code."
                );
            }
            self.copied.set(true);
            Ok(())
        });
    }
}

async fn android_action(op: &str, value: &str) -> Result<serde_json::Value> {
    nsh_core::element::host_call("android", serde_json::json!({"op": op, "value": value}))
        .await
        .map_err(|e| anyhow!(e.to_string()))
}

async fn confirmed(title: &str, description: String, action: &str) -> Result<bool> {
    let answer = alert_dialog()
        .title(title.to_owned())
        .description(description)
        .cancel("cancel", "Cancel")
        .destructive("confirm", action.to_owned())
        .show()
        .await
        .map_err(|e| anyhow!(e))?;
    Ok(answer.action.as_deref() == Some("confirm"))
}

pub(crate) fn screen(session: Arc<Session>) -> impl IntoElement {
    let app_folder = session.app_folder.clone();
    let folder = app_folder.unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Sync")
    });
    let s = Dashboard {
        owner: Owner::current(),
        profile: signal(None),
        folder: signal(folder),
        address: signal(String::new()),
        live: signal(session.live()),
        session: stored(session),
        loaded: signal(false),
        busy: signal(false),
        error: signal(String::new()),
        editor: signal(None),
        draft: signal(String::new()),
        copied: signal(false),
    };
    on_host_event("folder", move |data| {
        if let Some(path) = data.as_str() {
            s.folder.set(path.into());
        }
    });
    on_host_event("error", move |data| {
        if let Some(message) = data.as_str() {
            s.error.set(message.into());
        }
    });
    let revision = stored(s.live.with_untracked(|l| l.profile_revision));
    s.run(s.reload());
    s.update_live();
    set_interval(Duration::from_millis(450), move || {
        s.update_live();
        let current = s.live.with_untracked(|l| l.profile_revision);
        if current != revision.get() && !s.busy.get_untracked() {
            revision.replace(current);
            s.run(s.reload());
        }
    });
    views::page(s)
}
