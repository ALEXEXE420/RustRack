//! Kleine Bausteine im Stil des Datei-Explorers: Kapsel-Knöpfe, Schalter, Karten.

use crate::lang::t;
use crate::link::Link;
use crate::theme::{Palette, pt};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rustrack_shared::{Op, Reply};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Primary,
    Plain,
    Danger,
}

pub fn button(id: impl Into<ElementId>, icon: Option<L>, label: impl Into<SharedString>, kind: Kind, enabled: bool, p: &Palette) -> Stateful<Div> {
    let (bg, fg) = match kind {
        Kind::Primary => (p.accent, p.accent_text),
        Kind::Plain => (p.tile_bg, p.text),
        Kind::Danger => (p.danger.opacity(0.16), p.danger),
    };
    h_flex()
        .id(id)
        .h(px(32.))
        .px(px(14.))
        .gap(px(7.))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_size(pt(13.))
        .when(kind == Kind::Plain, |d| d.border_1().border_color(p.border))
        .when(enabled, |d| d.tab_index(0).cursor_pointer().hover(|s| s.opacity(0.85)).active(|s| s.opacity(0.7)))
        .when(!enabled, |d| d.opacity(0.4))
        .children(icon.map(|i| Icon::new(i).size(px(15.))))
        .child(label.into())
}

pub fn icon_button(id: impl Into<ElementId>, icon: L, p: &Palette) -> Stateful<Div> {
    let (hover, pressed) = (p.hover, p.pressed);
    div()
        .id(id)
        .flex()
        .size(px(30.))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded_full()
        .cursor_pointer()
        .text_color(p.text_secondary)
        .hover(move |s| s.bg(hover))
        .active(move |s| s.bg(pressed))
        .child(Icon::new(icon).size(px(16.)))
}

/// Schalter mit Kapsel-Daumen (Maße aus rustyfiles).
pub fn switch(id: impl Into<ElementId>, on: bool, p: &Palette) -> Stateful<Div> {
    let (w, h, tw, th) = (46., 20., 26., 18.);
    div()
        .id(id)
        .relative()
        .flex_shrink_0()
        .w(px(w))
        .h(px(h))
        .rounded_full()
        .cursor_pointer()
        .tab_index(0)
        .bg(if on { p.accent } else { p.text.opacity(0.16) })
        .child(div().absolute().top(px(1.)).left(px(if on { w - tw - 1. } else { 1. })).w(px(tw)).h(px(th)).rounded_full().bg(white()).shadow_sm())
}

pub fn card(p: &Palette) -> Div {
    v_flex().w_full().p(px(20.)).gap(px(14.)).rounded(px(14.)).bg(p.tile_bg).border_1().border_color(p.border)
}

pub fn title(text: impl Into<SharedString>) -> Div {
    div().truncate().text_size(pt(19.)).font_weight(FontWeight::SEMIBOLD).child(text.into())
}

pub fn notice(icon: L, color: Hsla, text: impl Into<SharedString>, p: &Palette) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .gap(px(10.))
        .p(px(12.))
        .rounded(px(10.))
        .bg(color.opacity(0.12))
        .child(Icon::new(icon).size(px(16.)).flex_shrink_0().mt(px(1.)).text_color(color))
        .child(div().flex_1().min_w_0().text_size(pt(13.)).text_color(p.text).child(text.into()))
}

pub fn field(label: impl Into<SharedString>, input: impl IntoElement, p: &Palette) -> Div {
    v_flex().min_w_0().gap(px(5.)).child(div().text_size(pt(12.)).text_color(p.text_secondary).child(label.into())).child(input)
}

/// Schalter mit Text; beides ist anklickbar.
pub fn label_switch(id: &'static str, on: bool, text: impl Into<SharedString>, p: &Palette) -> Stateful<Div> {
    h_flex().id((id, 1usize)).gap(px(12.)).cursor_pointer().child(switch(id, on, p)).child(div().text_size(pt(13.)).child(text.into()))
}

/// Auswahl aus wenigen Möglichkeiten
pub fn pill(id: impl Into<ElementId>, text: impl Into<SharedString>, on: bool, p: &Palette) -> Stateful<Div> {
    button(id, None, text, if on { Kind::Primary } else { Kind::Plain }, true, p)
}

/// Längerer Text zum Lesen, z. B. ein Protokoll
pub fn log_box(id: &'static str, text: SharedString, p: &Palette) -> Stateful<Div> {
    let text = if text.trim().is_empty() { t("Keine Ausgabe").into() } else { text };
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(14.))
        .rounded(px(12.))
        .bg(p.tile_bg)
        .border_1()
        .border_color(p.border)
        .font_family("Consolas")
        .text_size(pt(12.5))
        .child(text)
}

/// Fragt den Server, ohne die Oberfläche anzuhalten, und meldet die Antwort zurück.
pub fn ask<V: 'static>(
    link: &Link,
    op: Op,
    window: &mut Window,
    cx: &mut Context<V>,
    done: impl FnOnce(&mut V, Result<Reply, String>, &mut Window, &mut Context<V>) + 'static,
) {
    let rx = link.spawn(|l| async move { l.ask(op).await });
    cx.spawn_in(window, async move |this, cx| {
        let r = rx.await.unwrap_or_else(|_| Err(t("abgebrochen").into()));
        let _ = this.update_in(cx, |v, window, cx| {
            done(v, r, window, cx);
            cx.notify();
        });
    })
    .detach();
}
