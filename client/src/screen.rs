//! Reiter „Bildschirm“: einrichten, starten, ansehen und steuern.

use crate::lang::{t, tr};
use crate::keys::{self, TextSink};
use crate::link::{Link, RUNTIME};
use crate::rfb::{self, Frame, Input};
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, ask, button, notice, title};
use futures::StreamExt as _;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rustrack_shared::protocol::ScreenStatus;
use rustrack_shared::rights::Screen as Access;
use rustrack_shared::{Op, Reply};
use std::rc::Rc;
use std::sync::Arc;
use tokio::sync::mpsc;

struct Live {
    input: mpsc::UnboundedSender<Input>,
    image: Option<Arc<RenderImage>>,
    size: (u16, u16),
}

pub struct ScreenView {
    link: Link,
    status: Option<ScreenStatus>,
    busy: Option<SharedString>,
    error: Option<SharedString>,
    live: Option<Live>,
    focus: FocusHandle,
    /// Wo das Bild im Fenster liegt
    area: Bounds<Pixels>,
    buttons: u8,
}

impl ScreenView {
    pub fn new(link: Link, window: &mut Window, cx: &mut Context<Self>) -> Self {
        ask(&link, Op::ScreenStatus, window, cx, |this: &mut Self, r, window, cx| this.on_status(r, window, cx));
        ScreenView {
            link,
            status: None,
            busy: None,
            error: None,
            live: None,
            focus: cx.focus_handle(),
            area: Bounds::default(),
            buttons: 0,
        }
    }

    fn control(&self) -> bool {
        self.link.rights().screen == Access::Control
    }

    fn on_status(&mut self, r: Result<Reply, String>, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = None;
        match r {
            Ok(Reply::Screen(s)) => {
                self.status = Some(s);
                if s.running && self.live.is_none() {
                    self.connect(window, cx);
                }
            }
            Err(e) => self.error = Some(e.into()),
            _ => {}
        }
    }

    /// Führt die Schritte nacheinander aus und fragt danach den Stand ab.
    fn steps(&mut self, text: &'static str, ops: Vec<Op>, window: &mut Window, cx: &mut Context<Self>) {
        (self.busy, self.error) = (Some(text.into()), None);
        let rx = self.link.spawn(|l| async move {
            for op in ops {
                l.ask(op).await?;
            }
            l.ask(Op::ScreenStatus).await
        });
        cx.spawn_in(window, async move |this, cx| {
            let r = rx.await.unwrap_or_else(|_| Err(t("abgebrochen").into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.on_status(r, window, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (input, rx) = mpsc::unbounded_channel();
        let (out, mut frames) = futures::channel::mpsc::unbounded::<Frame>();
        let (end, ended) = tokio::sync::oneshot::channel();
        let link = self.link.clone();
        RUNTIME.spawn(async move {
            let _ = end.send(rfb::run(link, rx, out).await.err().map(|e| format!("{e:#}")));
        });
        self.live = Some(Live { input, image: None, size: (1, 1) });
        self.error = None;
        window.focus(&self.focus, cx);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(mut f) = frames.next().await {
                // Nur das neueste Bild zählt
                while let Ok(newer) = frames.try_recv() {
                    f = newer;
                }
                if this.update_in(cx, |s, window, cx| s.show(f, window, cx)).is_err() {
                    return;
                }
            }
            let why = ended.await.ok().flatten();
            let _ = this.update_in(cx, |s, window, cx| {
                if let Some(old) = s.live.take().and_then(|l| l.image) {
                    cx.drop_image(old, Some(window));
                }
                s.error = why.map(Into::into);
                if let Some(st) = &mut s.status {
                    st.running = false;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show(&mut self, f: Frame, window: &mut Window, cx: &mut Context<Self>) {
        let Some(live) = &mut self.live else { return };
        live.size = (f.w, f.h);
        if let Ok(frame) = ImageFrame::from_bgra(f.w.into(), f.h.into(), f.data, std::time::Duration::ZERO) {
            let old = live.image.replace(Arc::new(RenderImage::from_frames([frame])));
            if let Some(old) = old {
                cx.drop_image(old, Some(window));
            }
        }
        cx.notify();
    }

    fn key(&self, sym: u32, m: &Modifiers) {
        let Some(live) = self.live.as_ref().filter(|_| self.control()) else { return };
        let held: Vec<u32> = [(m.control, 0xffe3), (m.alt, 0xffe9), (m.shift, 0xffe1)].iter().filter(|h| h.0).map(|h| h.1).collect();
        let all = held.iter().map(|s| (true, *s)).chain([(true, sym), (false, sym)]).chain(held.iter().rev().map(|s| (false, *s)));
        for (down, sym) in all {
            let _ = live.input.send(Input::Key { down, sym });
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if ev.prefer_character_input || !self.control() {
            return;
        }
        let combo = k.modifiers.control || k.modifiers.alt;
        let mut chars = k.key.chars();
        let sym = match keys::named_keysym(&k.key) {
            // Die Leertaste kommt sonst als Text
            Some(0x20) if !combo => None,
            Some(s) => Some(s),
            None => match (chars.next(), chars.next()) {
                (Some(c), None) if combo => Some(keys::char_keysym(c)),
                _ => None,
            },
        };
        if let Some(s) = sym {
            cx.stop_propagation();
            self.key(s, &k.modifiers);
        }
    }

    fn pointer(&self, at: Point<Pixels>, buttons: u8) {
        let Some(live) = self.live.as_ref().filter(|_| self.control() && self.area.size.width > px(1.)) else { return };
        let pos = |v: Pixels, start: Pixels, len: Pixels, max: u16| (((v - start) / len).clamp(0., 1.) * f32::from(max - 1)).round() as u16;
        let _ = live.input.send(Input::Pointer {
            buttons,
            x: pos(at.x, self.area.left(), self.area.size.width, live.size.0),
            y: pos(at.y, self.area.top(), self.area.size.height, live.size.1),
        });
    }

    fn press(&mut self, button: MouseButton, down: bool, at: Point<Pixels>) {
        let bit = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 4,
            _ => return,
        };
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.pointer(at, self.buttons);
    }

    fn picture(&self, image: Option<Arc<RenderImage>>, (w, h): (u16, u16), cx: &mut Context<Self>) -> Stateful<Div> {
        let (entity, focus) = (cx.entity(), self.focus.clone());
        let mut view = div()
            .id("screen")
            .key_context(keys::CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_move(cx.listener(|s, ev: &MouseMoveEvent, _, _| s.pointer(ev.position, s.buttons)))
            .on_scroll(cx.listener(|s, ev: &ScrollEvent, _, _| {
                let y = match ev.delta {
                    ScrollDelta::Lines(p) => p.y,
                    ScrollDelta::Pixels(p) => p.y.into(),
                };
                let bit = if y > 0. { 8 } else { 16 };
                s.pointer(ev.position, s.buttons | bit);
                s.pointer(ev.position, s.buttons);
            }));
        for b in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            view = view
                .on_mouse_down(
                    b,
                    cx.listener(move |s, ev: &MouseDownEvent, window, cx| {
                        window.focus(&s.focus, cx);
                        s.press(b, true, ev.position);
                    }),
                )
                .on_mouse_up(b, cx.listener(move |s, ev: &MouseUpEvent, _, _| s.press(b, false, ev.position)))
                .on_mouse_up_out(b, cx.listener(move |s, ev: &MouseUpEvent, _, _| if s.buttons != 0 { s.press(b, false, ev.position) }));
        }
        view.child(
            canvas(
                |_, _, _| (),
                move |b, _, window, cx| {
                    let scale = (b.size.width / px(w.into())).min(b.size.height / px(h.into()));
                    let fit = size(px(f32::from(w) * scale), px(f32::from(h) * scale));
                    let area = Bounds::new(b.origin + point((b.size.width - fit.width) / 2., (b.size.height - fit.height) / 2.), fit);
                    entity.update(cx, |s, _| s.area = area);
                    if let Some(i) = image {
                        let _ = window.paint_image(area, area, Corners::all(px(6.)), i, 0, false);
                    }
                    let sink = TextSink {
                        cursor: area,
                        on_text: Rc::new(move |text, _, cx| {
                            let s = entity.read(cx);
                            text.chars().for_each(|c| s.key(keys::char_keysym(c), &Modifiers::default()));
                        }),
                    };
                    window.handle_input(&focus, sink, cx);
                },
            )
            .size_full(),
        )
    }
}

impl Render for ScreenView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let frame = v_flex().size_full().px(px(12.)).pb(px(12.)).pt(px(8.)).gap(px(10.));
        if let Some(live) = &self.live {
            let picture = self.picture(live.image.clone(), live.size, cx);
            let control = self.control();
            return frame
                .child(
                    h_flex()
                        .px(px(6.))
                        .gap(px(10.))
                        .child(div().flex_1().text_size(pt(12.5)).text_color(p.text_secondary).child(if live.image.is_none() {
                            t("Bild wird geladen …")
                        } else if control {
                            t("Ins Bild klicken, dann gehen Tastatur und Maus an den Server.")
                        } else {
                            t("Du kannst zusehen, aber nicht steuern.")
                        }))
                        .when(control, |d| {
                            d.child(button("off", Some(L::Power), t("Bildschirm beenden"), Kind::Plain, true, &p).on_click(cx.listener(|s, _, window, cx| {
                                s.steps(t("Bildschirm wird beendet …"), vec![Op::ScreenPower { on: false }], window, cx)
                            })))
                        }),
                )
                .child(div().flex_1().min_h_0().child(picture));
        }
        let status = self.status.unwrap_or_default();
        let admin = self.link.rights().accounts;
        let text = match (self.status, status.installed) {
            (None, _) => t("Wird geprüft …"),
            (_, true) => t("Der Bildschirm ist eingerichtet, aber gerade aus."),
            (_, false) if admin => {
                t("Auf diesem Server gibt es noch keinen Bildschirm. RustRack kann eine schlanke Oberfläche (Openbox mit Terminal) und einen VNC-Server installieren. Er läuft als eigener Linux-User und hat keinen offenen Port.")
            }
            (_, false) => t("Auf diesem Server gibt es noch keinen Bildschirm. Ein Admin kann ihn einrichten."),
        };
        let idle = self.status.is_some() && self.busy.is_none();
        frame.child(
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap(px(14.))
                .child(gpui_kit::component::Icon::new(L::Monitor).size(px(44.)).text_color(p.accent))
                .child(title(t("Bildschirm")))
                .child(div().max_w(px(460.)).text_center().text_size(pt(13.)).text_color(p.text_secondary).child(self.busy.clone().unwrap_or(text.into())))
                .children(self.error.clone().map(|e| div().max_w(px(560.)).child(notice(L::TriangleAlert, p.danger, tr(&e), &p))))
                .when(idle && status.installed && self.control(), |d| {
                    d.child(button("on", Some(L::Power), t("Starten"), Kind::Primary, true, &p).on_click(
                        cx.listener(|s, _, window, cx| s.steps(t("Bildschirm wird gestartet …"), vec![Op::ScreenPower { on: true }], window, cx)),
                    ))
                })
                .when(idle && !status.installed && admin, |d| {
                    d.child(button("setup", Some(L::Download), t("Einrichten"), Kind::Primary, true, &p).on_click(cx.listener(|s, _, window, cx| {
                        s.steps(t("Wird installiert, das kann ein paar Minuten dauern …"), vec![Op::ScreenSetup, Op::ScreenPower { on: true }], window, cx)
                    })))
                }),
        )
    }
}
