//! Shared controls use NSH's semantic theme roles and native input behavior.
use nsh_base::{button as pressable, input, progress, theme};
use nsh_core::{
    canvas::{LineCap, LineJoin},
    color::rgb,
    prelude::*,
};

#[derive(Clone, Copy)]
pub(crate) enum ButtonStyle {
    Primary,
    Secondary,
    OnAccent,
}

pub(crate) fn button(
    label: impl IntoReactive<SharedString>,
    style: ButtonStyle,
    disabled: impl Fn() -> bool + 'static,
    press: impl Fn() + 'static,
) -> impl ComponentBuilder {
    let fill = move || match style {
        ButtonStyle::Primary => theme().primary,
        ButtonStyle::Secondary => theme().secondary,
        ButtonStyle::OnAccent => theme().accent_foreground,
    };
    pressable()
        .disabled(disabled)
        .on_press(press)
        .min_h(px(44.0))
        .max_w(relative(1.0))
        .items_center()
        .justify_center()
        .px(|| px(if wide() { 16.0 } else { 8.0 }))
        .py_2()
        .rounded_lg()
        .cursor_pointer()
        .bg(fill)
        .transition_opacity()
        .hover(|s| s.opacity(0.88))
        .active(|s| s.opacity(0.75))
        .disabled_style(|s| s.opacity(0.48))
        .focus_visible(|s| {
            s.ring(px(2.0))
                .ring_color(move || match style {
                    ButtonStyle::OnAccent => theme().accent_foreground,
                    _ => theme().ring,
                })
                .ring_offset(px(2.0))
                .ring_offset_color(move || match style {
                    ButtonStyle::OnAccent => theme().accent,
                    _ => theme().card,
                })
        })
        .child(
            text(label)
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || match style {
                    ButtonStyle::Primary => theme().primary_foreground,
                    ButtonStyle::Secondary => theme().secondary_foreground,
                    ButtonStyle::OnAccent => theme().accent,
                }),
        )
}

pub(crate) fn heading(label: impl IntoReactive<SharedString>) -> Text {
    text(label)
        .text_xl()
        .font_weight(FontWeight::BOLD)
        .letter_spacing(px(-0.45))
        .text_color(move || theme().foreground)
}

pub(crate) fn note(label: impl IntoReactive<SharedString>) -> Text {
    text(label)
        .text_sm()
        .text_color(move || theme().muted_foreground)
}

pub(crate) fn error(message: Signal<String>) -> impl IntoElement {
    view()
        .p_3()
        .rounded_lg()
        .bg(move || theme().destructive.opacity(0.09))
        .accessibility_live_region(|| nsh_core::LiveRegion::Assertive)
        .child(
            text(move || message.get())
                .text_sm()
                .text_color(move || theme().destructive),
        )
}

#[derive(Clone, Copy)]
pub(crate) enum Icon {
    Folder,
    Pair,
    Settings,
    Activity,
    Code,
    Versions,
}

pub(crate) fn icon_tile(icon: Icon) -> View {
    let path = match icon {
        Icon::Folder => {
            "M2 7 Q2 5 4 5 H9 L12 8 H20 Q22 8 22 10 V18 Q22 20 20 20 H4 Q2 20 2 18 Z M3 10 H21"
        }
        Icon::Pair => {
            "M10 15 L8 17 A4 4 0 0 1 2.4 11.4 L6.4 7.4 A4 4 0 0 1 12 7.4 M14 9 L16 7 A4 4 0 0 1 21.6 12.6 L17.6 16.6 A4 4 0 0 1 12 16.6 M8 14 L16 10"
        }
        Icon::Settings => {
            "M3 7 H6 M12 7 H21 M3 17 H13 M19 17 H21 M12 7 A3 3 0 1 1 6 7 A3 3 0 1 1 12 7 M19 17 A3 3 0 1 1 13 17 A3 3 0 1 1 19 17"
        }
        Icon::Activity => "M2 13 H7 L10 5 L14 19 L17 11 H22",
        Icon::Versions => {
            "M8 3 H18 Q21 3 21 6 V16 M5 7 H14 Q17 7 17 10 V18 Q17 21 14 21 H5 Q2 21 2 18 V10 Q2 7 5 7 Z"
        }
        Icon::Code => "M9 5 L3 12 L9 19 M15 5 L21 12 L15 19",
    };
    view()
        .size(px(38.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded_lg()
        .bg(move || theme().secondary)
        .child(
            canvas(move || {
                Painter::new()
                    .scale(0.84, 0.84)
                    .stroke_style(color(theme().secondary_foreground))
                    .line_width(1.9)
                    .line_join(LineJoin::Round)
                    .line_cap(LineCap::Round)
                    .stroke_svg(path)
            })
            .size(px(21.0))
            .accessible(false),
        )
}

pub(crate) fn card(icon: Icon, title: &'static str) -> View {
    view()
        .min_w(px(0.0))
        .p_5()
        .gap_3()
        .rounded_2xl()
        .border_1()
        .border_color(move || theme().border)
        .bg(move || theme().card)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_3()
                .child(icon_tile(icon))
                .child(
                    heading(title)
                        .min_w(px(0.0))
                        .flex_shrink(1.0)
                        .role(AccessibilityRole::Header)
                        .accessibility_level(2),
                ),
        )
}

pub(crate) fn actions() -> View {
    view().gap_2().flex_row().flex_wrap()
}

pub(crate) fn field(
    label: &'static str,
    hint: &'static str,
    draft: Signal<String>,
    submit: impl Fn() + 'static,
) -> impl IntoElement {
    input()
        .test_id("entry")
        .label(label)
        .placeholder(hint)
        .auto_focus(true)
        .auto_correct(false)
        .auto_capitalize(AutoCapitalize::None)
        .value(move || draft.get())
        .on_change(move |v: &str| draft.set(v.into()))
        .on_submit(move |_: &str| submit())
        .min_h(px(48.0))
        .p_3()
        .border_1()
        .rounded_lg()
        .bg(move || theme().muted)
        .text_color(move || theme().foreground)
        .border_color(move || theme().input)
        .focus(|s| s.border_color(move || theme().ring))
}

pub(crate) fn brand() -> View {
    // The app icon's artwork, drawn at any density.
    let mark = canvas(
        Painter::new()
            .scale(40.0 / 48.0, 40.0 / 48.0)
            .fill_color(rgb(0x184f40))
            .fill_svg("M12 0 H36 Q48 0 48 12 V36 Q48 48 36 48 H12 Q0 48 0 36 V12 Q0 0 12 0 Z")
            .stroke_style(rgb(0xdbf4bd))
            .line_width(3.0)
            .line_join(LineJoin::Round)
            .line_cap(LineCap::Round)
            .stroke_svg(
                "M10 20 L16 14 H35 M30 9 L35 14 L30 19 M38 28 L32 34 H13 M18 29 L13 34 L18 39",
            ),
    );
    view()
        .flex_row()
        .gap_3()
        .items_center()
        .child(mark.size(px(40.0)).flex_shrink_0().accessible(false))
        .child(heading("LANSync").text_2xl().letter_spacing(px(-0.85)))
}

/// A bar on the accent color. Its value is a percentage.
pub(crate) fn progress_bar(percent: impl Fn() -> f32 + 'static) -> impl IntoElement {
    progress()
        .value(percent)
        .accessibility_label("Sync progress")
        .max_w(px(420.0))
        .track_style(|s| {
            s.rounded_full()
                .overflow_hidden()
                .bg(move || theme().accent_foreground.opacity(0.2))
        })
        .indicator_style(|s| {
            s.h(px(8.0))
                .rounded_full()
                .bg(move || theme().accent_foreground)
        })
}

pub(crate) fn wide() -> bool {
    window().width >= px(660.0)
}

pub(crate) fn hero(
    section: Option<&'static str>,
    title: impl IntoReactive<SharedString>,
    description: impl IntoReactive<SharedString>,
    progress: Option<AnyElement>,
    action: Option<AnyElement>,
) -> View {
    let mut copy = view().flex_1().min_w(px(0.0)).gap_3();
    if let Some(section) = section {
        copy = copy.child(
            text(section)
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || theme().accent_foreground.opacity(0.82)),
        );
    }
    let mut copy = copy
        .child(
            text(title)
                .role(AccessibilityRole::Header)
                .accessibility_level(1)
                .text_size(|| px(if wide() { 40.0 } else { 32.0 }))
                .letter_spacing(px(-1.3))
                .font_weight(FontWeight::BOLD)
                .text_color(move || theme().accent_foreground),
        )
        .child(
            text(description)
                .text_base()
                .max_w(px(420.0))
                .text_color(move || theme().accent_foreground.opacity(0.86)),
        )
        .child(progress);
    if let Some(action) = action {
        copy = copy.child(actions().child(action));
    }
    view()
        .min_h(|| px(if wide() { 212.0 } else { 0.0 }))
        .px(|| px(if wide() { 30.0 } else { 20.0 }))
        .py_5()
        .flex_row()
        .items_center()
        .gap_3()
        .rounded_2xl()
        .bg(move || theme().accent)
        .child(copy)
        .child(when(wide, crate::artwork::devices))
}
