//! The window owns the editor, asynchronous profile operations and live updates.
use crate::{
    Session,
    session::{Live, Profile, Role},
    ui::{
        self,
        ButtonStyle::{OnAccent, Primary, Secondary},
        Icon,
    },
};
use anyhow::{Result, anyhow, ensure};
use nsh_base::{alert_dialog, dialog, theme};
use nsh_core::{
    element::{Owner, Stored, blocking, on_host_event, set_interval, stored},
    prelude::*,
};
use std::{future::Future, path::PathBuf, sync::Arc, time::Duration};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Editor {
    Join,
    Rules,
    Address,
}

impl Editor {
    fn title(self) -> &'static str {
        match self {
            Self::Join => "Enter pairing code",
            Self::Rules => "Manage push rules",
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
        self.busy.get() || self.live.with(|v| v.running)
    }

    fn folder_path(self) -> PathBuf {
        self.profile
            .with(|p| p.as_ref().map(|p| p.folder.clone()))
            .unwrap_or_else(|| self.folder.get())
    }

    fn host(self) -> bool {
        self.profile
            .with(|p| p.as_ref().is_some_and(|p| p.role == Role::Host))
    }

    fn invitation(self) -> String {
        self.profile
            .with(|p| p.as_ref().and_then(|p| p.invitation.clone()))
            .unwrap_or_default()
    }

    fn rules(self) -> Vec<String> {
        self.profile
            .with(|p| p.as_ref().map(|p| p.push.clone()))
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

    async fn command(self, op: &'static str, value: String) -> Result<()> {
        let session = self.session.get();
        let folder = self.folder_path();
        if let Some(previous) = blocking(move || session.action(op, &value, &folder)).await?? {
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
            let op = match mode {
                Editor::Join => "join",
                Editor::Rules => "add-rule",
                Editor::Address => "address",
            };
            self.command(op, value).await?;
            if mode == Editor::Rules {
                self.draft.set(String::new());
            } else {
                self.edit(None);
            }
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
        let op = if self.live.with_untracked(|l| l.running) {
            "pause"
        } else {
            "start"
        };
        self.run(async move {
            if self.session.with(|s| s.app_folder.is_some()) {
                android_action(op, "").await?;
            } else {
                self.command(op, String::new()).await?;
            }
            self.update_live();
            Ok(())
        });
    }

    fn update_live(self) {
        let live = self.session.with(|s| s.live());
        #[cfg(target_os = "android")]
        let live = crate::android::display_live(live, self.error);
        self.live.set(live);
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
    let peers = stored(s.live.with_untracked(|l| l.peers));
    s.run(s.reload());
    s.update_live();
    set_interval(Duration::from_millis(450), move || {
        s.update_live();
        let count = s.live.with_untracked(|l| l.peers);
        if count != peers.get() && !s.busy.get_untracked() {
            peers.replace(count);
            s.run(s.reload());
        }
    });
    let paired = move || s.profile.with(Option::is_some);
    let header = view()
        .flex_row()
        .flex_wrap()
        .justify_between()
        .items_center()
        .gap_3()
        .child(ui::brand())
        .child(when(
            move || s.loaded.get(),
            move || {
                view()
                    .flex_row()
                    .gap_2()
                    .items_center()
                    .px_3()
                    .py_2()
                    .rounded_full()
                    .bg(move || theme().secondary)
                    .child(view().size(px(7.0)).rounded_full().bg(move || {
                        if paired() {
                            theme().primary
                        } else {
                            theme().muted_foreground
                        }
                    }))
                    .child(
                        text(move || {
                            s.profile.with(|p| match p.as_ref().map(|p| &p.role) {
                                None => "Not paired",
                                Some(Role::Host) => "Invitation creator",
                                Some(Role::Guest) => "Joined device",
                            })
                        })
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || theme().secondary_foreground),
                    )
            },
        ));
    let page = view()
        .w_full()
        .max_w(px(1000.0))
        .self_center()
        .p(|| px(if ui::wide() { 28.0 } else { 16.0 }))
        .gap_5()
        .child(header)
        .child(when(
            move || s.editor.get().is_none() && !s.error.get().is_empty(),
            move || {
                let reload = ui::button(
                    "Reload profile",
                    Secondary,
                    move || s.busy.get(),
                    move || s.run(s.reload()),
                );
                view()
                    .gap_2()
                    .child(ui::error(s.error))
                    .child(ui::actions().child(reload))
            },
        ))
        .child(
            when(
                move || s.loaded.get(),
                move || {
                    let overview = when(paired, move || status(s)).otherwise(|| {
                        ui::hero(
                            None,
                            "Pair a device",
                            "Sync a folder with another device on your local network.",
                            None,
                        )
                    });
                    let details = view()
                        .flex_row()
                        .flex_wrap()
                        .gap_4()
                        .child(folder_card(s))
                        .child(
                            when(paired, move || transfer_settings(s))
                                .otherwise(move || pairing(s)),
                        );
                    view()
                        .gap_4()
                        .child(overview)
                        .child(when(
                            move || !s.invitation().is_empty(),
                            move || invitation(s),
                        ))
                        .child(details)
                        .child(when(paired, move || activity(s)))
                },
            )
            .otherwise(|| ui::note("Opening profile…")),
        );
    view()
        .flex_1()
        .p_safe_area()
        .bg(move || theme().background)
        .child(scroll().flex_1().child(page))
        .child(when(
            move || s.editor.get().is_some(),
            move || editor(s, s.editor.get_untracked().unwrap()),
        ))
}

fn invitation(s: Dashboard) -> impl IntoElement {
    let code = view()
        .w(px(340.0))
        .max_w(relative(1.0))
        .flex_grow(1.0)
        .rounded_lg()
        .p_3()
        .bg(move || theme().muted)
        .child(
            text(move || s.invitation())
                .font_family("monospace")
                .text_base()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || theme().foreground)
                .select_text(),
        );
    let copy = ui::button(
        move || {
            if s.copied.get() {
                "Code copied"
            } else {
                "Copy code"
            }
        },
        Secondary,
        move || s.busy.get(),
        move || s.copy(),
    );
    ui::card(Icon::Code, "Pairing code")
        .child(ui::note(
            "Enter this code on the new device, then start sync on both devices.",
        ))
        .child(ui::actions().items_center().child(code).child(copy))
}

// A pair of cards shares the available width and wraps in reading order on phones.
fn detail_card(icon: Icon, title: &'static str) -> View {
    ui::card(icon, title)
        .w(px(288.0))
        .max_w(relative(1.0))
        .flex_grow(1.0)
}

fn folder_card(s: Dashboard) -> impl IntoElement {
    let app_folder = move || {
        s.session
            .with(|v| v.app_folder.as_ref() == Some(&s.folder_path()))
    };
    detail_card(Icon::Folder, "Sync folder")
        .child(
            ui::note(move || {
                if app_folder() {
                    "LANSync files".into()
                } else {
                    s.folder_path().display().to_string()
                }
            })
            .select_text(),
        )
        .child(when(app_folder, || {
            ui::note("Available in Android’s file picker.")
        }))
        .child(ui::actions().mt(Length::Auto).child(ui::button(
            move || {
                if s.profile.with(Option::is_some) {
                    "Browse files"
                } else {
                    "Choose folder"
                }
            },
            Secondary,
            move || s.busy.get(),
            move || s.folder_action(),
        )))
}

fn pairing(s: Dashboard) -> impl IntoElement {
    detail_card(Icon::Pair, "Device pairing")
        .child(ui::note(
            "Invite another device, or join with a code from the invitation creator.",
        ))
        .child(
            ui::actions()
                .mt(Length::Auto)
                .child(ui::button(
                    "Create invitation",
                    Primary,
                    move || s.busy.get(),
                    move || s.run(s.command("invite", String::new())),
                ))
                .child(ui::button(
                    "Enter pairing code",
                    Secondary,
                    move || s.busy.get(),
                    move || s.edit(Some(Editor::Join)),
                )),
        )
}

fn status(s: Dashboard) -> impl IntoElement {
    ui::hero(
        Some("Folder sync"),
        move || {
            s.live.with(|live| {
                if live.status == "Up to date" {
                    "Peer synced".into()
                } else {
                    live.status.clone()
                }
            })
        },
        move || {
            let Some(p) = s.profile.get() else {
                return String::new();
            };
            let mut label = match (p.peer_count, p.role) {
                (0, _) => "Awaiting first connection".into(),
                (_, Role::Guest) => "Paired · Automatic host selection".into(),
                (1, _) => "1 paired device".into(),
                (count, _) => format!("{count} paired devices"),
            };
            s.live.with(|l| {
                if !l.last_sync.is_empty() {
                    label.push_str(&format!(" · Last sync {}", l.last_sync));
                }
            });
            label
        },
        Some(
            ui::button(
                move || {
                    if s.live.with(|l| l.running) {
                        "Pause sync"
                    } else {
                        "Start sync"
                    }
                },
                OnAccent,
                move || s.busy.get(),
                move || s.sync(),
            )
            .into_element(),
        ),
    )
}

fn transfer_settings(s: Dashboard) -> impl IntoElement {
    let locked = move || s.locked();
    detail_card(Icon::Rules, "Transfer settings")
        .child(ui::note(move || match s.rules().len() {
            0 => "Two-way sync for all files.".into(),
            1 => "1 push rule active.".into(),
            n => format!("{n} push rules active."),
        }))
        .child(when(
            move || s.live.with(|l| l.running),
            || ui::note("Pause sync to change settings."),
        ))
        .child(
            ui::actions()
                .mt(Length::Auto)
                .child(ui::button(
                    "Manage push rules",
                    Secondary,
                    locked,
                    move || s.edit(Some(Editor::Rules)),
                ))
                .child(when(
                    move || s.host() && s.invitation().is_empty(),
                    move || {
                        ui::button("Add device", Secondary, locked, move || {
                            s.run(s.command("add-device", String::new()))
                        })
                    },
                ))
                .child(when(
                    move || !s.host(),
                    move || {
                        ui::button("Connection", Secondary, locked, move || {
                            s.edit(Some(Editor::Address))
                        })
                    },
                )),
        )
}

fn activity(s: Dashboard) -> impl IntoElement {
    view()
        .gap_4()
        .child(
            ui::card(Icon::Activity, "Recent activity").child(
                ui::note(move || {
                    s.live.with(|l| {
                        if l.activity.is_empty() {
                            "No transfers yet.".into()
                        } else {
                            l.activity.clone()
                        }
                    })
                })
                .select_text(),
            ),
        )
        .child(ui::actions().child(ui::button(
            "Change folder or pairing",
            Secondary,
            move || s.locked(),
            move || {
                s.run(async move {
                    if confirmed(
                        "Set up a new connection?",
                        "This device will forget its paired devices, push rules, and sync history."
                            .into(),
                        "Set up again",
                    )
                    .await?
                    {
                        s.command("unpair", String::new()).await?;
                    }
                    Ok(())
                })
            },
        )))
}

fn editor(s: Dashboard, mode: Editor) -> impl IntoElement {
    let (hint, submit) = match mode {
        Editor::Join => ("Pairing code", "Join"),
        Editor::Address => ("192.168.1.20:43174", "Save"),
        Editor::Rules => ("Outbox/**", "Add rule"),
    };
    let icon = match mode {
        Editor::Join => Icon::Code,
        Editor::Rules => Icon::Rules,
        Editor::Address => Icon::Pair,
    };
    let mut body = view().gap_4().p_5().child(
        view()
            .flex_row()
            .items_center()
            .gap_3()
            .child(ui::icon_tile(icon))
            .child(ui::heading(mode.title()).min_w(px(0.0)).flex_shrink(1.0)),
    );
    if mode == Editor::Address {
        body = body.child(ui::note(
            "Leave blank for automatic LAN discovery. To prefer a device, enter its IPv4 address and port. Use the invitation creator for the first sync.",
        ));
    }
    if mode == Editor::Rules {
        body = body.child(ui::note(if s.host() { "Matching files are removed here after every paired device confirms delivery." } else { "Matching files are removed here after the invitation creator confirms delivery." }))
            .child(each(move || s.rules(), String::clone, move |pattern, _| {
                ui::button(move || format!("Remove {}", pattern.get()), Secondary, move || s.locked(), move || {
                    let rule = pattern.get_untracked();
                    s.run(async move {
                        if confirmed("Remove this rule?", format!("Two-way sync will resume for {rule}. Archived files can return to this device."), "Remove").await? {
                            s.command("remove-rule", rule).await?;
                        }
                        Ok(())
                    });
                })
            }));
    }
    let content = body
        .child(ui::field(hint, s.draft, move || s.submit(mode)))
        .child(when(
            move || !s.error.get().is_empty(),
            move || ui::error(s.error),
        ))
        .child(
            ui::actions()
                .child(ui::button(
                    submit,
                    Primary,
                    move || {
                        s.locked()
                            || (mode != Editor::Address && s.draft.with(|v| v.trim().is_empty()))
                    },
                    move || s.submit(mode),
                ))
                .child(ui::button(
                    if mode == Editor::Rules {
                        "Done"
                    } else {
                        "Cancel"
                    },
                    Secondary,
                    move || s.busy.get(),
                    move || s.edit(None),
                )),
        );
    let panel = view()
        .w_full()
        .max_w(px(480.0))
        .max_h(relative(0.9))
        .rounded_2xl()
        .border_1()
        .border_color(move || theme().border)
        .bg(move || theme().card);
    let panel = panel.child(scroll().flex_shrink(1.0).child(content));
    dialog()
        .label(mode.title())
        .animation(if nsh_core::element::reduce_motion() {
            ModalAnimation::None
        } else {
            ModalAnimation::Fade
        })
        .on_cancel(move |_: &()| {
            if !s.busy.get_untracked() {
                s.edit(None);
            }
        })
        .child(
            view()
                .flex_1()
                .p_safe_area()
                .p_4()
                .justify_center()
                .items_center()
                .bg(nsh_core::color::rgb(0x0b201a).to_hsla().opacity(0.56))
                .child(panel),
        )
}
