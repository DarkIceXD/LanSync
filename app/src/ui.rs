//! Shared controls use NSH's semantic theme roles and native input behavior.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use nsh_base::{button as pressable, input, theme};
use nsh_core::{element::IntoReactive, prelude::*};

pub(crate) fn button(
    label: impl IntoReactive<SharedString>,
    primary: bool,
    disabled: impl Fn() -> bool + 'static,
    press: impl Fn() + 'static,
) -> impl IntoElement {
    pressable()
        .disabled(disabled)
        .on_press(press)
        .min_h(px(44.0))
        .items_center()
        .justify_center()
        .px_4()
        .py_2()
        .rounded_lg()
        .border_1()
        .transition_opacity()
        .border_color(move || {
            if primary {
                theme().primary
            } else {
                theme().secondary
            }
        })
        .bg(move || {
            if primary {
                theme().primary
            } else {
                theme().secondary
            }
        })
        .hover(|s| s.opacity(0.86))
        .active(|s| s.opacity(0.72))
        .disabled_style(|s| s.opacity(0.48))
        .focus_visible(|s| s.border_color(move || theme().ring))
        .child(
            text(label)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || {
                    if primary {
                        theme().primary_foreground
                    } else {
                        theme().secondary_foreground
                    }
                }),
        )
}

pub(crate) fn heading(label: impl IntoReactive<SharedString>) -> Text {
    text(label)
        .text_xl()
        .font_weight(FontWeight::BOLD)
        .text_color(move || theme().foreground)
}

pub(crate) fn note(label: impl IntoReactive<SharedString>) -> Text {
    text(label)
        .text_base()
        .text_color(move || theme().muted_foreground)
}

pub(crate) fn error(message: Signal<String>) -> impl IntoElement {
    text(move || message.get()).text_color(move || theme().destructive)
}

pub(crate) fn card(title: &'static str) -> View {
    view()
        .p_4()
        .gap_3()
        .rounded_xl()
        .border_1()
        .border_color(move || theme().border)
        .bg(move || theme().card)
        .child(
            text(title)
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || theme().card_foreground),
        )
}

pub(crate) fn actions() -> View {
    view().gap_2().flex_row().flex_wrap()
}

pub(crate) fn field(
    hint: &'static str,
    draft: Signal<String>,
    submit: impl Fn() + 'static,
) -> impl IntoElement {
    input()
        .test_id("entry")
        .label(hint)
        .placeholder(hint)
        .auto_correct(false)
        .auto_capitalize(AutoCapitalize::None)
        .value(move || draft.get())
        .on_change(move |v: &str| draft.set(v.into()))
        .on_submit(move |_: &str| submit())
        .min_h(px(44.0))
        .p_3()
        .border_1()
        .rounded_lg()
        .bg(move || theme().card)
        .text_color(move || theme().foreground)
        .border_color(move || theme().input)
}

pub(crate) fn brand() -> impl IntoElement {
    let mark = STANDARD.encode(include_bytes!("../assets/mark.png"));
    view()
        .flex_row()
        .gap_3()
        .items_center()
        .child(image(format!("data:image/png;base64,{mark}")).size(px(34.0)))
        .child(
            text("LANSync")
                .text_xl()
                .font_weight(FontWeight::BOLD)
                .text_color(move || theme().primary),
        )
}
