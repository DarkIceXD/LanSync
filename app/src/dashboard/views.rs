//! Dashboard rendering. State and asynchronous commands live in the parent controller.
use super::*;

pub(super) fn page(s: Dashboard) -> impl IntoElement {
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
                                Some(ProfileRole::Creator) => "Invitation creator",
                                Some(ProfileRole::Joined) => "Joined device",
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
                // Only a failed launch leaves nothing else to act on.
                let resolve = ui::button(
                    move || {
                        if s.loaded.get() {
                            "Dismiss"
                        } else {
                            "Try again"
                        }
                    },
                    Secondary,
                    move || s.busy.get(),
                    move || {
                        if s.loaded.get_untracked() {
                            s.error.set(String::new());
                        } else {
                            s.run(s.reload());
                        }
                    },
                );
                view()
                    .gap_2()
                    .child(ui::error(s.error))
                    .child(ui::actions().child(resolve))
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
                            when(paired, move || device_settings(s)).otherwise(move || pairing(s)),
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
            .otherwise(move || {
                when(
                    move || s.error.with(String::is_empty),
                    || ui::note("Opening profile…"),
                )
            }),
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
                    move || s.run(s.command(Action::Invite(s.folder_path()))),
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
        move || s.live.with(|live| live.status.label().to_owned()),
        move || {
            let Some(p) = s.profile.get() else {
                return String::new();
            };
            match s.live.with(|l| (l.status, l.failure.clone())) {
                (Status::Failed, failure) if !failure.is_empty() => return failure,
                (Status::Synced { conflicts }, _) if conflicts > 0 => {
                    return format!(
                        "{conflicts} {} not synced. See Recent activity, rename one version, and it will sync again.",
                        if conflicts == 1 {
                            "file was"
                        } else {
                            "files were"
                        }
                    );
                }
                _ => (),
            }
            let mut label = match (p.peer_count.unwrap_or(0), p.role) {
                (0, _) => "Awaiting first connection".into(),
                (_, ProfileRole::Joined) => "Paired · Connects automatically".into(),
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
                    if s.live.with(|l| l.status.running()) {
                        "Pause sync"
                    } else {
                        "Start sync"
                    }
                },
                OnAccent,
                move || s.busy.get() || s.live.with(|l| l.status == Status::Stopping),
                move || s.sync(),
            )
            .into_element(),
        ),
    )
}

fn device_settings(s: Dashboard) -> impl IntoElement {
    let locked = move || s.locked();
    detail_card(Icon::Settings, "Device settings")
        .child(ui::note(move || {
            if s.host() {
                if s.invitation().is_empty() {
                    "Invite another device to sync this folder."
                } else {
                    "Use the pairing code above to add a device."
                }
            } else {
                "Devices connect automatically on your local network."
            }
        }))
        .child(when(
            move || s.live.with(|l| l.status.running()),
            || ui::note("Pause sync to change settings."),
        ))
        .child(
            ui::actions()
                .mt(Length::Auto)
                .child(when(
                    move || s.host() && s.invitation().is_empty(),
                    move || {
                        ui::button("Add device", Secondary, locked, move || {
                            s.run(s.command(Action::AddDevice))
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
                        "This device will forget its paired devices and sync history. Your files stay in the folder. Pairing again needs a new code.".into(),
                        "Set up again",
                    )
                    .await?
                    {
                        s.command(Action::Unpair).await?;
                    }
                    Ok(())
                })
            },
        )))
}

fn editor(s: Dashboard, mode: Editor) -> impl IntoElement {
    let (label, hint, submit) = match mode {
        Editor::Join => ("Pairing code", "Pairing code", "Join"),
        Editor::Address => ("Preferred device address", "192.168.1.20", "Save"),
    };
    let icon = match mode {
        Editor::Join => Icon::Code,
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
            "Leave blank to find devices automatically. To prefer one, enter its IPv4 address, adding a port only if it doesn’t use 43174. Use the invitation creator for the first sync.",
        ));
    }
    let content = body
        .child(ui::field(label, hint, s.draft, move || s.submit(mode)))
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
                    "Cancel",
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
