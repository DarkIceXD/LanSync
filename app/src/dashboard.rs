//! The window's state and its asynchronous profile operations.
mod views;

use crate::{
    activity::{self, Entry},
    platform,
    session::{Live, Session, Status, sentence},
    ui::{
        self,
        ButtonStyle::{OnAccent, Primary, Secondary},
        Icon,
    },
};
use anyhow::{Error, Result};
use lansync::{Choice, DEFAULT_PORT, Device, Keep, Profile, Store, parse_address};
use nsh_base::{alert_dialog, dialog, theme};
use nsh_core::{
    element::{Owner, Stored, blocking, set_interval, stored},
    prelude::*,
};
use std::{future::Future, path::PathBuf, sync::Arc, time::Duration};

/// What covers the page.
#[derive(Clone, PartialEq, Eq)]
enum Sheet {
    Join,
    Address,
    Choose(Choice),
}

impl Sheet {
    fn title(&self) -> &'static str {
        match self {
            Self::Join => "Enter pairing code",
            Self::Address => "Connection",
            Self::Choose(_) => "Which version do you want?",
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
    sheet: Signal<Option<Sheet>>,
    draft: Signal<String>,
    copied: Signal<bool>,
}

impl Dashboard {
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

    /// Says how long the code lasts.
    fn validity(self) -> String {
        let expires = self.profile.with(|p| p.as_ref().and_then(|p| p.expires));
        let until = expires.map_or_else(String::new, activity::time);
        format!("It works for one device, until {until}.")
    }

    // Whether the code ran out since the profile was read.
    fn expired(self) -> bool {
        let expires = |p: &Option<Profile>| p.as_ref().and_then(|p| p.expires);
        let expires = self.profile.with_untracked(expires);
        expires.is_some_and(|at| at <= activity::seconds())
    }

    /// Whether this device can hand out a code, and did not do so already.
    fn can_invite(self) -> bool {
        let joined = |p: &Option<Profile>| p.as_ref().is_some_and(|p| p.joined);
        self.profile.with(joined) && self.invitation().is_empty()
    }

    fn show(self, sheet: Option<Sheet>) {
        self.error.set(String::new());
        let address = self
            .profile
            .with_untracked(|p| p.as_ref().and_then(|p| p.address))
            .filter(|_| sheet == Some(Sheet::Address));
        self.draft
            .set(address.map_or_else(String::new, |address| address.to_string()));
        self.sheet.set(sheet);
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

    async fn open(self) -> Result<()> {
        self.reload().await?;
        self.resume().await
    }

    /// Syncs unless the user paused that.
    async fn resume(self) -> Result<()> {
        let session = self.session.get();
        let paired = self.profile.with_untracked(Option::is_some);
        if !paired || session.paused() || session.live().status.running() {
            return Ok(());
        }
        let started = platform::start(session).await;
        self.update_live();
        started
    }

    /// Changes the profile. Sync has to stop for that, but goes on afterwards.
    async fn change(
        self,
        change: impl FnOnce(&Store) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.act(|session| session.change(change)).await
    }

    async fn act(self, act: impl FnOnce(&Session) -> Result<()> + Send + 'static) -> Result<()> {
        let session = self.session.get();
        let done = blocking(move || act(&session)).await?;
        let resumed = self.open().await;
        self.update_live();
        done.and(resumed)
    }

    /// As `change`, but also ends a pause, during which no device could join.
    async fn pair(self, change: impl FnOnce(&Store) -> Result<()> + Send + 'static) -> Result<()> {
        let session = self.session.get();
        self.change(move |store| {
            change(store)?;
            session.unpause()
        })
        .await
    }

    fn submit(self, join: bool) {
        let value = self.draft.get_untracked().trim().to_owned();
        if self.busy.get_untracked() || (join && value.is_empty()) {
            return;
        }
        self.run(async move {
            if join {
                let folder = self.folder_path();
                let name = platform::device_name();
                self.pair(move |store| store.join(&folder, &name, &value))
                    .await?;
            } else {
                let address = match value.as_str() {
                    "" => None,
                    value => Some(parse_address(value)?),
                };
                self.change(move |store| store.set_address(address)).await?;
            }
            self.show(None);
            Ok(())
        });
    }

    fn invite(self) {
        self.run(async move {
            let folder = self.folder_path();
            let name = platform::device_name();
            self.pair(move |store| store.invite(&folder, &name).map(drop))
                .await
        });
    }

    fn add_device(self) {
        self.run(self.pair(|store| store.add_device().map(drop)));
    }

    fn cancel_code(self) {
        self.run(self.change(Store::cancel_invitation));
    }

    fn remove_device(self, device: Device) {
        self.run(async move {
            let title = format!("Remove {}?", device.name);
            let confirmed = confirmed(
                &title,
                "It keeps the files it has, but the devices of this group stop syncing with it as soon as they hear of this. To return, it needs a new code.",
                "Remove device",
                true,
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
                "Unpair this device?",
                "It will forget its paired devices and sync history. Your files stay in the folder. Pairing again needs a new code, and the others list this device until you remove it there.",
                "Unpair",
                true,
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

    fn settle(self, choice: Choice, keep: Keep) {
        self.run(async move {
            self.act(move |session| session.settle(&choice, keep))
                .await?;
            self.show(None);
            Ok(())
        });
    }

    fn open_file(self, path: &str) {
        let file = path
            .split('/')
            .fold(self.folder_path(), |to, name| to.join(name));
        self.run(platform::open_file(file));
    }

    fn browse(self) {
        self.run(async move { platform::browse(self.folder_path()).await });
    }

    fn choose_folder(self) {
        self.run(async move {
            let Some(folder) = platform::choose_folder().await? else {
                return Ok(());
            };
            if self.profile.with_untracked(Option::is_none) {
                self.folder.set(folder);
                return Ok(());
            }
            let description = format!(
                "{}\n\nThe new folder fills up from your other devices, and they get the files that are already in it. The files in the current folder stay there, but no longer sync.",
                platform::describe(&folder),
            );
            let confirmed = confirmed(
                "Sync this folder instead?",
                &description,
                "Change folder",
                false,
            );
            if folder != self.folder_path() && confirmed.await? {
                self.act(move |session| session.change_folder(&folder))
                    .await?;
            }
            Ok(())
        });
    }

    fn sync(self) {
        let session = self.session.get();
        if session.live().status.running() {
            let paused = session.pause();
            self.error
                .set(paused.map_or_else(sentence, |()| String::new()));
            self.update_live();
            return;
        }
        self.run(async move {
            session.unpause()?;
            self.resume().await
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

async fn confirmed(
    title: &str,
    description: &str,
    action: &str,
    destructive: bool,
) -> Result<bool> {
    let dialog = alert_dialog()
        .title(title.to_owned())
        .description(description.to_owned())
        .cancel("cancel", "Cancel");
    let dialog = if destructive {
        dialog.destructive("confirm", action.to_owned())
    } else {
        dialog.action("confirm", action.to_owned())
    };
    let answer = dialog.show().await.map_err(Error::msg)?;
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
        sheet: signal(None),
        draft: signal(String::new()),
        copied: signal(false),
    };
    s.run(s.open());
    set_interval(Duration::from_millis(450), move || {
        s.update_live();
        let count = s.live.with_untracked(|l| l.device_changes);
        let changed = count != device_changes.get() || s.expired();
        if changed && !s.busy.get_untracked() {
            device_changes.replace(count);
            s.run(s.reload());
        }
    });
    views::page(s)
}
