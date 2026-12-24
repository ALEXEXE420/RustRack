//! Texteditor in einem eigenen Fenster: eine Textdatei auf dem Server ändern und sicher zurückspeichern.

use crate::lang::{t, tr};
use crate::tf;
use crate::link::Link;
use crate::remote::{self, Text};
use rustrack_shared::protocol::FileAction;
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, button, notice};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::{Icon, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

enum Ask {
    /// Auf dem Server hat sich die Datei seit dem Öffnen geändert
    Changed,
    /// Fenster schließen, obwohl nicht gespeichert ist
    Close,
}

pub struct TextEditor {
    link: Link,
    path: String,
    crlf: bool,
    stamp: u64,
    state: Entity<EditorState>,
    /// Zählt Änderungen; gespeichert ist, was beim letzten Speichern der Stand war
    edits: u64,
    saved_at: u64,
    saving: bool,
    closing: bool,
    ask: Option<Ask>,
    error: Option<SharedString>,
    info: Option<SharedString>,
    _sub: Subscription,
}

/// Öffnet die schon geladene Datei in einem neuen Fenster.
pub fn open(link: Link, text: Text, cx: &mut App) -> anyhow::Result<()> {
    let name = text.path.rsplit('/').next().unwrap_or_default().to_string();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(None, size(px(920.), px(680.)), cx)),
        window_min_size: Some(size(px(480.), px(320.))),
        ..TitleBar::window_options()
    };
    cx.open_window_sync(options, |window, cx| {
        window.set_window_title(&format!("{name} – RustRack"));
        let view = cx.new(|cx| TextEditor::new(link, text, window, cx));
        let weak = view.downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            weak.update(cx, |e, cx| {
                let may = e.closing || !e.dirty();
                if !may {
                    e.ask = Some(Ask::Close);
                    cx.notify();
                }
                may
            })
            .unwrap_or(true)
        });
        cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
    })?;
    Ok(())
}

impl TextEditor {
    fn new(link: Link, t: Text, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = cx.new(|cx| EditorState::new(window, cx).soft_wrap(false).default_value(t.text));
        state.update(cx, |s, cx| s.focus(window, cx));
        let _sub = cx.subscribe(&state, |this, _, ev: &InputEvent, cx| {
            if let InputEvent::Change = ev {
                this.edits += 1;
                this.info = None;
                cx.notify();
            }
        });
        TextEditor {
            link,
            path: t.path,
            crlf: t.crlf,
            stamp: t.stamp,
            state,
            edits: 0,
            saved_at: 0,
            saving: false,
            closing: false,
            ask: None,
            error: None,
            info: None,
            _sub,
        }
    }

    fn dirty(&self) -> bool {
        self.edits != self.saved_at
    }

    fn save(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        (self.saving, self.error, self.info, self.ask) = (true, None, None, None);
        let text = self.state.read(cx).value().to_string();
        let (path, crlf, stamp, at) = (self.path.clone(), self.crlf, self.stamp, self.edits);
        let rx = self.link.spawn(move |l| async move {
            if !force && remote::changed(&l, &path, stamp).await? {
                return Ok(None);
            }
            l.logged(FileAction::Edit, std::slice::from_ref(&path), None, remote::save_text(&l, &path, &text, crlf)).await.map(Some)
        });
        cx.spawn_in(window, async move |this, cx| {
            let r = rx.await;
            let _ = this.update_in(cx, |e, window, cx| {
                e.saving = false;
                match r {
                    Ok(Ok(Some(stamp))) => {
                        (e.stamp, e.saved_at) = (stamp, at);
                        e.info = Some(t("Gespeichert.").into());
                        if e.closing {
                            window.remove_window();
                        }
                    }
                    Ok(Ok(None)) => e.ask = Some(Ask::Changed),
                    Ok(Err(err)) => (e.error, e.closing) = (Some(tf!("Nicht gespeichert: {}", format!("{err:#}")).into()), false),
                    Err(_) => e.error = Some(t("Nicht gespeichert: Die Verbindung zum Server ist beendet.").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn ask_view(&self, ask: &Ask, p: &Palette, cx: &mut Context<Self>) -> Div {
        let (text, yes, no) = match ask {
            Ask::Changed => (t("Die Datei wurde inzwischen auf dem Server geändert. Mit deinem Stand überschreiben?"), t("Überschreiben"), t("Abbrechen")),
            Ask::Close => (t("Deine Änderungen sind noch nicht gespeichert."), t("Speichern und schließen"), t("Verwerfen")),
        };
        let close = matches!(ask, Ask::Close);
        notice(L::TriangleAlert, p.warn, text, p)
            .items_center()
            .child(button("ask-yes", Some(L::Check), yes, Kind::Primary, true, p).on_click(cx.listener(move |this, _, window, cx| {
                if close {
                    this.closing = true;
                    this.save(false, window, cx);
                } else {
                    this.save(true, window, cx);
                }
            })))
            .child(button("ask-no", None, no, if close { Kind::Danger } else { Kind::Plain }, true, p).on_click(cx.listener(move |this, _, window, cx| {
                this.ask = None;
                if close {
                    this.closing = true;
                    window.remove_window();
                } else {
                    // Kam die Warnung beim Schließen, bleibt das Fenster nach „Abbrechen“ offen
                    this.closing = false;
                }
                cx.notify();
            })))
            .when(close, |d| {
                d.child(button("ask-stay", None, t("Weiter bearbeiten"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
                    (this.ask, this.closing) = (None, false);
                    cx.notify();
                })))
            })
    }
}

impl Render for TextEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::solid(cx);
        let dirty = self.dirty();
        let name = self.path.rsplit('/').next().unwrap_or_default().to_string();
        let state = if self.saving {
            t("Wird gespeichert …").to_string()
        } else if dirty {
            t("Nicht gespeichert").to_string()
        } else {
            self.info.as_ref().map_or_else(String::new, ToString::to_string)
        };
        let toolbar = h_flex()
            .flex_shrink_0()
            .px(px(16.))
            .py(px(10.))
            .gap(px(10.))
            .child(Icon::new(L::FileText).size(px(16.)).text_color(p.accent))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().text_size(pt(14.)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name)))
                    .child(div().truncate().text_size(pt(11.5)).text_color(p.text_tertiary).child(SharedString::from(self.path.clone()))),
            )
            .child(div().text_size(pt(12.)).text_color(if dirty { p.warn } else { p.text_tertiary }).child(SharedString::from(state)))
            .child(
                button("save", Some(L::Save), t("Speichern"), Kind::Primary, !self.saving, &p)
                    .when(!self.saving, |d| d.on_click(cx.listener(|this, _, window, cx| this.save(false, window, cx)))),
            );
        let foot = tf!("UTF-8 · {} · Strg+S speichert", if self.crlf { t("Windows-Zeilenenden (CRLF)") } else { t("Linux-Zeilenenden (LF)") });
        v_flex()
            .size_full()
            .bg(p.window_bg)
            .text_color(p.text)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let k = &ev.keystroke;
                if k.modifiers.control && !k.modifiers.alt && k.key == "s" {
                    this.save(false, window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                TitleBar::new().bg(transparent_black()).border_b_0().child(
                    h_flex()
                        .gap(px(8.))
                        .child(Icon::new(L::Server).size(px(15.)).text_color(p.accent))
                        .child(div().text_size(pt(13.)).font_weight(FontWeight::SEMIBOLD).child(t("RustRack Texteditor"))),
                ),
            )
            .child(toolbar)
            .children(self.ask.as_ref().map(|a| div().px(px(16.)).pb(px(10.)).child(self.ask_view(a, &p, cx))))
            .children(self.error.clone().map(|e| div().px(px(16.)).pb(px(10.)).child(notice(L::TriangleAlert, p.danger, tr(&e), &p))))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .mx(px(16.))
                    .rounded(px(10.))
                    .overflow_hidden()
                    .border_1()
                    .border_color(p.border)
                    .bg(p.content_bg)
                    .child(Editor::new(&self.state).h_full().font_family("Consolas").text_size(pt(13.5))),
            )
            .child(div().flex_shrink_0().px(px(18.)).py(px(8.)).text_size(pt(11.5)).text_color(p.text_tertiary).child(SharedString::from(foot)))
    }
}
