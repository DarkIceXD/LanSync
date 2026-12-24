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
                        if s.connected() {
                            theme().primary
                        } else {
                            theme().muted_foreground
                        }
                    }))
                    .child(
                        text(move || {
                            if s.connected() {
                                "Paired"
                            } else {
                                "Not paired"
                            }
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
                        .child(when(move || s.connected(), move || devices(s)))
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
    detail_card(Icon::Folder, "Sync folder")
        .child(ui::note(move || platform::describe(&s.folder_path())).select_text())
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
            "Invite another device, or join with a code from any device that already syncs.",
        ))
        .child(
            ui::actions()
                .mt(Length::Auto)
                .child(ui::button(
                    "Create invitation",
                    Primary,
                    move || s.busy.get(),
                    move || s.invite(),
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
                (Status::Syncing(progress), _) => return progress.to_string(),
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
            let mut label = match p.others.len() {
                0 => "Awaiting first connection".into(),
                1 => "1 paired device".into(),
                count => format!("{count} paired devices"),
            };
            s.live.with(|l| {
                if !l.last_sync.is_empty() {
                    label.push_str(&format!(" · Last sync {}", l.last_sync));
                }
            });
            label
        },
        Some(
            when(
                move || s.live.with(|l| matches!(l.status, Status::Syncing(_))),
                move || {
                    ui::progress_bar(move || {
                        s.live.with(|l| match l.status {
                            Status::Syncing(progress) => progress.percent(),
                            _ => 0.0,
                        })
                    })
                },
            )
            .into_element(),
        ),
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
            if s.invitation().is_empty() {
                "Devices connect automatically on your local network."
            } else {
                "Use the pairing code above to add a device."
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
                    move || s.connected() && s.invitation().is_empty(),
                    move || ui::button("Add device", Secondary, locked, move || s.add_device()),
                ))
                .child(ui::button("Connection", Secondary, locked, move || {
                    s.edit(Some(Editor::Address))
                })),
        )
}

// The IDs tell devices with the same name apart.
fn device_row(name: impl IntoReactive<SharedString>, id: impl IntoReactive<SharedString>) -> View {
    let label = view()
        .flex_1()
        .min_w(px(0.0))
        .child(
            text(name)
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || theme().foreground),
        )
        .child(ui::note(id));
    view()
        .flex_row()
        .items_center()
        .gap_3()
        .min_h(px(44.0))
        .child(label)
}

fn devices(s: Dashboard) -> impl IntoElement {
    let this = move || s.devices().0;
    let others = each(
        move || s.devices().1,
        |device| device.id.clone(),
        move |device, _| {
            let remove = ui::button(
                "Remove",
                Secondary,
                move || s.locked(),
                move || s.remove_device(device.get_untracked()),
            )
            .accessibility_label(move || format!("Remove {}", device.get().name));
            device_row(move || device.get().name, move || device.get().id).child(remove)
        },
    );
    ui::card(Icon::Pair, "Devices")
        .child(device_row(
            move || this().map(|d| d.name).unwrap_or_default(),
            move || this().map_or_else(String::new, |d| format!("{} · This device", d.id)),
        ))
        .child(others)
}

fn activity(s: Dashboard) -> impl IntoElement {
    view()
        .gap_4()
        .child(
            ui::card(Icon::Activity, "Recent activity").child(
                ui::note(move || {
                    s.live.with(|l| {
                        if l.activity.is_empty() {
                            return "No transfers yet.".into();
                        }
                        let lines: Vec<_> = l.activity.iter().map(String::as_str).collect();
                        lines.join("\n")
                    })
                })
                .select_text(),
            ),
        )
        .child(ui::actions().child(ui::button(
            "Change folder or pairing",
            Secondary,
            move || s.locked(),
            move || s.unpair(),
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
            "Leave blank to find devices automatically. To prefer one, enter its IPv4 address, adding a port only if it doesn’t use 43174. For the first sync, use the device that shows the pairing code.",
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
    let panel = panel.child(
        scroll()
            .flex_shrink(1.0)
            // Otherwise the first tap on a button only closes the keyboard.
            .keyboard_taps(KeyboardTaps::Handled)
            .child(content),
    );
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
                .pb_keyboard()
                .bg(nsh_core::color::rgb(0x0b201a).to_hsla().opacity(0.56))
                .child(
                    view()
                        .flex_1()
                        .min_h(px(0.0))
                        .p_safe_area()
                        .p_4()
                        .justify_center()
                        .items_center()
                        .child(panel),
                ),
        )
}
