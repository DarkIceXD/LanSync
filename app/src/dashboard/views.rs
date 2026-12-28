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
            move || s.sheet.with(Option::is_none) && !s.error.get().is_empty(),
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
                            s.run(s.open());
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
                            move || s.live.with(|l| !l.choices.is_empty()),
                            move || choices(s),
                        ))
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
            move || s.sheet.with(Option::is_some),
            move || sheet(s, s.sheet.get_untracked().unwrap()),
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
    let cancel = ui::button(
        "Cancel code",
        Secondary,
        move || s.busy.get(),
        move || s.cancel_code(),
    );
    ui::card(Icon::Code, "Pairing code")
        .child(ui::note(move || {
            format!(
                "Enter this code in LANSync on the new device, with both on the same network. {}",
                s.validity(),
            )
        }))
        .child(
            ui::actions()
                .items_center()
                .child(code)
                .child(copy)
                .child(cancel),
        )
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
        .child(
            ui::actions()
                .mt(Length::Auto)
                .child(when(
                    move || s.profile.with(Option::is_some),
                    move || {
                        ui::button(
                            "Browse files",
                            Secondary,
                            move || s.busy.get(),
                            move || s.browse(),
                        )
                    },
                ))
                .child(ui::button(
                    move || {
                        if s.profile.with(Option::is_some) {
                            "Change folder"
                        } else {
                            "Choose folder"
                        }
                    },
                    Secondary,
                    move || s.busy.get(),
                    move || s.choose_folder(),
                )),
        )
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
                    move || s.show(Some(Sheet::Join)),
                )),
        )
}

fn status(s: Dashboard) -> impl IntoElement {
    ui::hero(
        Some("Folder sync"),
        move || {
            let others = s.devices().1;
            s.live.with(|live| live.headline(&others))
        },
        move || {
            s.profile.with(|profile| match profile {
                Some(profile) => s.live.with(|live| live.explanation(profile)),
                None => String::new(),
            })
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
    let busy = move || s.busy.get();
    detail_card(Icon::Settings, "Device settings")
        .child(ui::note(move || {
            if s.invitation().is_empty() {
                "Devices connect automatically on your local network."
            } else {
                "Use the pairing code above to add a device."
            }
        }))
        .child(when(
            // Whoever connects by address has to enter any other port.
            move || {
                s.live
                    .with(|l| l.status.running() && ![0, DEFAULT_PORT].contains(&l.port))
            },
            move || {
                ui::note(move || {
                    let port = s.live.with(|l| l.port);
                    format!("To connect by address, others need port {port}.")
                })
            },
        ))
        .child(
            ui::actions()
                .mt(Length::Auto)
                .child(when(
                    move || s.can_invite(),
                    move || ui::button("Add device", Secondary, busy, move || s.add_device()),
                ))
                .child(ui::button("Connection", Secondary, busy, move || {
                    s.show(Some(Sheet::Address))
                })),
        )
}

fn row(title: impl IntoReactive<SharedString>, detail: impl IntoReactive<SharedString>) -> View {
    let label = view()
        .flex_1()
        .min_w(px(0.0))
        .child(
            text(title)
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || theme().foreground),
        )
        .child(ui::note(detail));
    view()
        .flex_row()
        .items_center()
        .gap_3()
        .min_h(px(44.0))
        .child(label)
}

fn devices(s: Dashboard) -> impl IntoElement {
    let this = move || s.devices().0;
    // Only the IDs tell devices with the same name apart.
    let detail = move |state: String, device: &Device| {
        let (this, others) = s.devices();
        let same = |other: &Device| other.name == device.name;
        if this.iter().chain(&others).filter(|d| same(d)).count() < 2 {
            state
        } else if state.is_empty() {
            device.id.clone()
        } else {
            format!("{state} · {}", device.id)
        }
    };
    let others = each(
        move || s.devices().1,
        |device| device.id.clone(),
        move |device, _| {
            let remove = ui::button(
                "Remove",
                Secondary,
                move || s.busy.get(),
                move || s.remove_device(device.get_untracked()),
            )
            .accessibility_label(move || format!("Remove {}", device.get().name));
            let state = move || {
                let device = device.get();
                detail(s.live.with(|l| l.device_state(&device.id)), &device)
            };
            row(move || device.get().name, state).child(remove)
        },
    );
    ui::card(Icon::Pair, "Devices")
        .child(row(
            move || this().map(|d| d.name).unwrap_or_default(),
            move || this().map_or_else(String::new, |d| detail("This device".into(), &d)),
        ))
        .child(others)
}

fn activity(s: Dashboard) -> impl IntoElement {
    let entries = each(
        move || -> Vec<Entry> {
            s.live
                .with(|l| l.activity.entries.iter().cloned().collect())
        },
        |entry| entry.id,
        |entry, _| row(move || entry.get().title(), move || entry.get().detail()),
    );
    let empty = when(
        move || s.live.with(|l| l.activity.entries.is_empty()),
        || ui::note("Nothing yet. Files that sync show up here."),
    );
    view()
        .gap_4()
        .child(
            ui::card(Icon::Activity, "Recent activity")
                .child(empty)
                .child(entries),
        )
        .child(ui::actions().child(ui::button(
            "Unpair this device",
            Secondary,
            move || s.busy.get(),
            move || s.unpair(),
        )))
}

fn choices(s: Dashboard) -> impl IntoElement {
    let open = each(
        move || s.live.with(|l| l.choices.clone()),
        |choice| choice.copy.clone(),
        move |choice, _| {
            let choose = ui::button(
                "Choose",
                Primary,
                move || s.busy.get(),
                move || s.show(Some(Sheet::Choose(choice.get_untracked()))),
            )
            .accessibility_label(move || {
                format!(
                    "Choose a version of {}",
                    activity::file_name(&choice.get().path)
                )
            });
            row(
                move || activity::file_name(&choice.get().path),
                move || {
                    let place = activity::location(&choice.get().path);
                    activity::details([&place, "Edited on two devices"])
                },
            )
            .child(choose)
        },
    );
    ui::card(Icon::Versions, "Choose a version").child(open)
}

fn sheet(s: Dashboard, sheet: Sheet) -> impl IntoElement {
    let title = sheet.title();
    let (icon, content) = match sheet {
        Sheet::Join => (Icon::Code, editor(s, true).into_element()),
        Sheet::Address => (Icon::Pair, editor(s, false).into_element()),
        Sheet::Choose(choice) => (Icon::Versions, chooser(s, choice).into_element()),
    };
    let content = view()
        .gap_4()
        .p_5()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_3()
                .child(ui::icon_tile(icon))
                .child(ui::heading(title).min_w(px(0.0)).flex_shrink(1.0)),
        )
        .child(when(
            move || !s.error.get().is_empty(),
            move || ui::error(s.error),
        ))
        .child(content);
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
        .label(title)
        .animation(if nsh_core::element::reduce_motion() {
            ModalAnimation::None
        } else {
            ModalAnimation::Fade
        })
        .on_cancel(move |_: &()| {
            if !s.busy.get_untracked() {
                s.show(None);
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

fn close(s: Dashboard, label: &'static str) -> impl IntoElement {
    ui::button(label, Secondary, move || s.busy.get(), move || s.show(None))
}

// Edits the pairing code to join with, or else the address to connect to.
fn editor(s: Dashboard, join: bool) -> impl IntoElement {
    let (label, hint, submit) = if join {
        ("Pairing code", "Pairing code", "Join")
    } else {
        ("Preferred device address", "192.168.1.20", "Save")
    };
    let mut body = view().gap_4();
    if !join {
        body = body.child(ui::note(
            "Leave blank to find devices automatically. To prefer one, enter its IPv4 address, adding a port only if it doesn’t use 43174. For the first sync, use the device that shows the pairing code.",
        ));
    }
    body.child(ui::field(label, hint, s.draft, move || s.submit(join)))
        .child(
            ui::actions()
                .child(ui::button(
                    submit,
                    Primary,
                    move || s.busy.get() || (join && s.draft.with(|v| v.trim().is_empty())),
                    move || s.submit(join),
                ))
                .child(close(s, "Cancel")),
        )
}

// Says where the second version of a file comes from, and the one that kept the name.
fn origins(choice: &Choice, this: Option<&Device>, others: &[Device]) -> [String; 2] {
    // The user deletes a version by this, so it must not mix up devices of the same name.
    let shared = |name: &str| others.iter().any(|other| other.name == name);
    let from = |device: &str| match this {
        Some(this) if this.name == device && !shared(device) => "From this device".to_owned(),
        _ => format!("From {device}"),
    };
    // With two devices, the version that kept the name comes from the other one.
    let mut rest = this
        .into_iter()
        .chain(others)
        .filter(|d| d.name != choice.device);
    let other = match (rest.next(), rest.next(), others.len()) {
        (Some(device), None, 1) => from(&device.name),
        _ => "The other version".to_owned(),
    };
    [from(&choice.device), other]
}

fn chooser(s: Dashboard, choice: Choice) -> impl IntoElement {
    let (this, others) = s.devices();
    let [second, first] = origins(&choice, this.as_ref(), &others);
    let version = |label: String, path: &str, keep: Keep| {
        let (path, choice) = (path.to_owned(), choice.clone());
        let open = ui::button(
            "Open",
            Secondary,
            move || s.busy.get(),
            move || s.open_file(&path),
        )
        .accessibility_label(format!("Open: {label}"));
        let keep = ui::button(
            "Keep",
            Primary,
            move || s.busy.get(),
            move || s.settle(choice.clone(), keep),
        )
        .accessibility_label(format!("Keep: {label}"));
        view()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                text(label)
                    .flex_1()
                    .min_w(px(0.0))
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(move || theme().foreground),
            )
            .child(open)
            .child(keep)
    };
    let both = choice.clone();
    view()
        .gap_4()
        .child(ui::note(format!(
            "{} was edited on two devices before they could sync. The version you don’t keep is deleted on all your devices.",
            activity::file_name(&choice.path),
        )))
        .child(version(second, &choice.copy, Keep::Copy))
        .child(version(first, &choice.path, Keep::Original))
        .child(
            ui::actions()
                .child(ui::button(
                    "Keep both",
                    Secondary,
                    move || s.busy.get(),
                    move || s.settle(both.clone(), Keep::Both),
                ))
                .child(close(s, "Cancel")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_only_from_this_device_if_no_other_has_its_name() {
        let device = |name: &str| Device {
            id: name.into(),
            name: name.into(),
        };
        let shown = |copy, others: &[&str]| {
            let choice = Choice::parse(&format!("a (conflict from {copy}, ab12)")).unwrap();
            let others: Vec<_> = others.iter().map(|name| device(name)).collect();
            origins(&choice, Some(&device("PC")), &others)
        };
        assert_eq!(shown("PC", &["Phone"]), ["From this device", "From Phone"]);
        assert_eq!(
            shown("Phone", &["Phone"]),
            ["From Phone", "From this device"]
        );
        assert_eq!(shown("PC", &["PC"]), ["From PC", "The other version"]);
        let several = ["From this device", "The other version"];
        assert_eq!(shown("PC", &["Phone", "Tablet"]), several);
    }
}
