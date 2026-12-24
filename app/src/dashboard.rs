//! The window's state and its asynchronous profile operations.
mod views;

use crate::{
    platform,
    session::{Live, Session, Status, sentence},
    ui::{
        self,
        ButtonStyle::{OnAccent, Primary, Secondary},
        Icon,
    },
};
use anyhow::{Error, Result};
use lansync::{Device, Profile, Store, parse_address};
use nsh_base::{alert_dialog, dialog, theme};
use nsh_core::{
    element::{Owner, Stored, blocking, set_interval, stored},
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

    /// This device's own entry, then the others it is paired with.
    fn devices(self) -> (Option<Device>, Vec<Device>) {
        self.profile.with(|p| match p {
            Some(p) => (Some(p.this.clone()), p.others.clone()),
            None => (None, Vec::new()),
        })
    }

    fn connected(self) -> bool {
        self.profile
            .with(|p| p.as_ref().is_some_and(|p| !p.others.is_empty()))
    }

    fn invitation(self) -> String {
        self.profile
            .with(|p| p.as_ref().and_then(|p| p.invitation.clone()))
            .unwrap_or_default()
    }

    fn edit(self, mode: Option<Editor>) {
        self.error.set(String::new());
        let address = self
            .profile
            .with_untracked(|p| p.as_ref().and_then(|p| p.address))
            .filter(|_| mode == Some(Editor::Address));
        self.draft
            .set(address.map_or_else(String::new, |address| address.to_string()));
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
                    self.error.set(sentence(&e));
                }
                self.busy.set(false);
            })
        });
    }

    async fn reload(self) -> Result<()> {
        let session = self.session.get();
        let profile = blocking(move || session.profile()).await??;
        let invitation = |p: &Option<Profile>| p.as_ref().and_then(|p| p.invitation.clone());
        if self.profile.with_untracked(invitation) != invitation(&profile) {
            self.copied.set(false);
        }
        self.profile.set(profile);
        self.loaded.set(true);
        Ok(())
    }

    async fn change(
        self,
        change: impl FnOnce(&Store) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let session = self.session.get();
        blocking(move || session.change(change)).await??;
        self.reload().await
    }

    fn submit(self, mode: Editor) {
        let value = self.draft.get_untracked().trim().to_owned();
        if self.locked() || (mode == Editor::Join && value.is_empty()) {
            return;
        }
        self.run(async move {
            match mode {
                Editor::Join => {
                    let folder = self.folder_path();
                    let name = platform::device_name();
                    self.change(move |store| store.join(&folder, &name, &value))
                        .await?;
                }
                Editor::Address => {
                    let address = match value.as_str() {
                        "" => None,
                        value => Some(parse_address(value)?),
                    };
                    self.change(move |store| store.set_address(address)).await?;
                }
            }
            self.edit(None);
            Ok(())
        });
    }

    fn invite(self) {
        self.run(async move {
            let folder = self.folder_path();
            let name = platform::device_name();
            self.change(move |store| store.invite(&folder, &name).map(drop))
                .await
        });
    }

    fn add_device(self) {
        self.run(self.change(|store| store.add_device().map(drop)));
    }

    fn remove_device(self, device: Device) {
        self.run(async move {
            let title = format!("Remove {}?", device.name);
            let confirmed = confirmed(
                &title,
                "It keeps the files it has, but the devices of this group stop syncing with it as soon as they hear of this. To return, it needs a new code.",
                "Remove device",
            );
            if confirmed.await? {
                self.change(move |store| store.remove_device(&device.id))
                    .await?;
            }
            Ok(())
        });
    }

    fn unpair(self) {
        self.run(async move {
            let confirmed = confirmed(
                "Set up a new connection?",
                "This device will forget its paired devices and sync history. Your files stay in the folder. Pairing again needs a new code, and the others list this device until you remove it there.",
                "Set up again",
            );
            if confirmed.await? {
                self.folder.set(self.folder_path());
                let session = self.session.get();
                blocking(move || session.unpair()).await??;
                self.update_live();
                self.reload().await?;
            }
            Ok(())
        });
    }

    fn folder_action(self) {
        self.run(async move {
            if self.profile.with_untracked(Option::is_some) {
                platform::browse(self.folder_path()).await?;
            } else if let Some(folder) = platform::choose_folder().await? {
                self.folder.set(folder);
            }
            Ok(())
        });
    }

    fn sync(self) {
        let session = self.session.get();
        if session.live().status.running() {
            session.stop();
            self.update_live();
            return;
        }
        self.run(async move {
            let started = platform::start(session).await;
            self.update_live();
            started
        });
    }

    fn update_live(self) {
        let live = self.session.with(|s| s.live());
        if self.live.with_untracked(|old| *old != live) {
            self.live.set(live);
        }
    }

    fn copy(self) {
        self.run(async move {
            platform::copy_code(self.invitation()).await?;
            self.copied.set(true);
            Ok(())
        });
    }
}

async fn confirmed(title: &str, description: &str, action: &str) -> Result<bool> {
    let answer = alert_dialog()
        .title(title.to_owned())
        .description(description.to_owned())
        .cancel("cancel", "Cancel")
        .destructive("confirm", action.to_owned())
        .show()
        .await
        .map_err(Error::msg)?;
    Ok(answer.action.as_deref() == Some("confirm"))
}

pub(crate) fn screen(session: Arc<Session>) -> impl IntoElement {
    let live = session.live();
    let device_changes = stored(live.device_changes);
    let s = Dashboard {
        owner: Owner::current(),
        session: stored(session),
        folder: signal(platform::default_folder()),
        profile: signal(None),
        live: signal(live),
        loaded: signal(false),
        busy: signal(false),
        error: signal(String::new()),
        editor: signal(None),
        draft: signal(String::new()),
        copied: signal(false),
    };
    s.run(s.reload());
    set_interval(Duration::from_millis(450), move || {
        s.update_live();
        let count = s.live.with_untracked(|l| l.device_changes);
        if count != device_changes.get() && !s.busy.get_untracked() {
            device_changes.replace(count);
            s.run(s.reload());
        }
    });
    views::page(s)
}
