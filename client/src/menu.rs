//! Pop-up-Menüs in einem eigenen kleinen Fenster: Nur so bekommen sie ein eigenes Material (Mica, Acryl, HyperGlass) und dürfen über
//! den Rand des Hauptfensters ragen. Aufbau nach den Menüs von rustyfiles (MIT, Özer Güzel).

use crate::dock;
use crate::glass::{self, Glass};
use crate::look;
use crate::theme::{Palette, pt};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::rc::Rc;
use std::time::{Duration, Instant};

type Run = Rc<dyn Fn(&mut Window, &mut App)>;

pub enum Item {
    Line,
    Entry { icon: Option<L>, label: SharedString, danger: bool, checked: bool, run: Run },
}

pub fn entry(icon: L, label: impl Into<SharedString>, run: impl Fn(&mut Window, &mut App) + 'static) -> Item {
    Item::Entry { icon: Some(icon), label: label.into(), danger: false, checked: false, run: Rc::new(run) }
}

const ROW: f32 = 30.;
const LINE: f32 = 9.;
const PAD: f32 = 4.;

/// Das offene Menü samt dem Knopf, zu dem es gehört, und welches zuletzt wann zuging
#[derive(Default)]
struct Open {
    menu: Option<(AnyWindowHandle, &'static str)>,
    closed: Option<(Instant, &'static str)>,
}
impl Global for Open {}

/// Ging gerade erst ein Menü zu? Dann war der Klick auf seinen Knopf zum Schließen gedacht.
fn just_closed(id: &str, cx: &App) -> bool {
    cx.try_global::<Open>().and_then(|o| o.closed).is_some_and(|(t, i)| i == id && t.elapsed() < Duration::from_millis(250))
}

pub fn close(cx: &mut App) {
    let open = cx.default_global::<Open>();
    if let Some((w, id)) = open.menu.take() {
        open.closed = Some((Instant::now(), id));
        cx.defer(move |cx| {
            let _ = w.update(cx, |_, w, _| w.remove_window());
        });
    }
}

/// Wohin mit einem Menü der Größe `size`, das an `at` aufgehen soll: ganz auf den Bildschirm `area`, zur Not nach oben und links.
fn place(at: Point<Pixels>, size: Size<Pixels>, area: Bounds<Pixels>) -> Bounds<Pixels> {
    let m = px(8.);
    let x = at.x.min(area.right() - size.width - m).max(area.left() + m);
    let y = if at.y + size.height + m > area.bottom() { at.y - size.height } else { at.y };
    Bounds { origin: point(x, y.max(area.top() + m)), size }
}

/// Öffnet das Menü `id` an `at` (Koordinaten im Fenster `owner`). Die Aktionen laufen im Hauptfenster, wenn das Menü zu ist.
pub fn open(id: &'static str, items: Vec<Item>, width: f32, at: Point<Pixels>, owner: &mut Window, cx: &mut App) {
    close(cx);
    let height = items.iter().map(|i| if matches!(i, Item::Line) { LINE } else { ROW }).sum::<f32>() + 2. * PAD;
    let area = owner.display(cx).map_or_else(|| owner.bounds(), |d| d.bounds());
    let bounds = place(owner.bounds().origin + at, size(px(width), px(height.min(f32::from(area.size.height) - 16.))), area);
    let (liquid, material) = look::get().menu_material(glass::shown() || dock::docked() && look::get().wants_glass());
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: owner.display(cx).map(|d| d.id()),
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: material,
        ..Default::default()
    };
    let main = owner.window_handle();
    let opened = cx.open_window_sync(options, |window, cx| {
        window.set_window_title("RustRack Menü");
        let dark = cx.theme().mode.is_dark();
        glass::style_popup(window, dark);
        let glass = if liquid { Glass::popup(window, dark) } else { Glass::default() };
        cx.new(|cx| Menu::new(items, main, glass, material == WindowBackgroundAppearance::Opaque, window, cx))
    });
    match opened {
        Ok(h) => cx.default_global::<Open>().menu = Some((h.into(), id)),
        Err(e) => eprintln!("Menü nicht geöffnet: {e:#}"),
    }
}

struct Menu {
    items: Vec<Item>,
    main: AnyWindowHandle,
    glass: Glass,
    opaque: bool,
    /// mit den Pfeiltasten oder der Maus gewählt
    at: Option<usize>,
    was_active: bool,
    focus: FocusHandle,
    _sub: Subscription,
}

impl Menu {
    fn new(items: Vec<Item>, main: AnyWindowHandle, glass: Glass, opaque: bool, window: &mut Window, cx: &mut Context<Self>) -> Menu {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // Ein Klick irgendwo anders nimmt dem Menü den Vordergrund: Dann geht es zu
        let _sub = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.was_active = true;
            } else if this.was_active {
                this.shut(false, window, cx);
            }
        });
        // Bis das Glas sein erstes Bild gemalt hat (oder ausfällt)
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(true) = this.update_in(cx, |m, window, cx| {
                if m.glass.poll(window) {
                    cx.notify();
                }
                m.glass.waiting()
            }) {
                cx.background_executor().timer(Duration::from_millis(15)).await;
            }
        })
        .detach();
        Menu { items, main, glass, opaque, at: None, was_active: window.is_window_active(), focus, _sub }
    }

    fn shut(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let me = window.window_handle();
        let open = cx.default_global::<Open>();
        if let Some((_, id)) = open.menu.take_if(|m| m.0 == me) {
            open.closed = Some((Instant::now(), id));
        }
        window.remove_window();
        if back {
            let main = self.main;
            cx.defer(move |cx| {
                let _ = main.update(cx, |_, w, _| w.activate_window());
            });
        }
    }

    fn choose(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Item::Entry { run, .. }) = self.items.get(i) else { return };
        let (run, main) = (run.clone(), self.main);
        self.shut(true, window, cx);
        cx.defer(move |cx| {
            let _ = main.update(cx, |_, w, cx| run(w, cx));
        });
    }

    fn step(&mut self, down: bool) {
        let n = self.items.len();
        let mut i = self.at.unwrap_or(if down { n - 1 } else { 0 });
        for _ in 0..n {
            i = if down { (i + 1) % n } else { (i + n - 1) % n };
            if matches!(self.items[i], Item::Entry { .. }) {
                self.at = Some(i);
                return;
            }
        }
    }
}

impl Render for Menu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let fill = if self.glass.attached() || self.glass.failed() { p.menu_glass(self.glass.plain()) } else { p.menu_fill(self.opaque) };
        let rows = self.items.iter().enumerate().map(|(i, item)| match item {
            Item::Line => div().h(px(1.)).mx(px(6.)).my(px((LINE - 1.) / 2.)).flex_shrink_0().bg(p.border).into_any_element(),
            Item::Entry { icon, label, danger, checked, .. } => h_flex()
                .id(i)
                .h(px(ROW))
                .flex_shrink_0()
                .px(px(10.))
                .gap(px(10.))
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(pt(13.))
                .when(*danger, |d| d.text_color(p.danger))
                .when(self.at == Some(i), |d| d.bg(p.selection))
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if this.at != Some(i) {
                        this.at = Some(i);
                        cx.notify();
                    }
                }))
                .children(icon.map(|i| Icon::new(i).size(px(15.)).text_color(if *danger { p.danger } else { p.text_secondary })))
                .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                .when(*checked, |d| d.child(Icon::new(L::Check).size(px(14.)).text_color(p.accent)))
                .on_click(cx.listener(move |this, _, window, cx| this.choose(i, window, cx)))
                .into_any_element(),
        });
        v_flex()
            .id("menu")
            .size_full()
            .overflow_y_scroll()
            .p(px(PAD))
            .bg(fill)
            .font_family(cx.theme().font_family.clone())
            .text_color(p.text)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                match ev.keystroke.key.as_str() {
                    "escape" => this.shut(true, window, cx),
                    "down" => this.step(true),
                    "up" => this.step(false),
                    "enter" | "space" => {
                        if let Some(i) = this.at {
                            this.choose(i, window, cx);
                        }
                    }
                    _ => return,
                }
                cx.notify();
            }))
            .children(rows)
    }
}

/// Knopf mit dem aktuellen Wert, der beim Klick die Auswahl aufklappt.
pub fn dropdown<T: Copy + PartialEq + 'static>(
    id: &'static str,
    current: T,
    choices: Vec<(T, &'static str)>,
    p: &Palette,
    pick: impl Fn(T, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    const W: f32 = 210.;
    let label = choices.iter().find(|c| c.0 == current).map_or("", |c| c.1);
    let place = Rc::new(std::cell::Cell::new(Bounds::<Pixels>::default()));
    let (probe, pick) = (place.clone(), Rc::new(pick));
    let (hover, pressed) = (p.hover, p.pressed);
    h_flex()
        .id(id)
        .relative()
        .w(px(W))
        .h(px(32.))
        .flex_shrink_0()
        .px(px(12.))
        .gap(px(8.))
        .rounded(px(8.))
        .bg(p.tile_bg)
        .border_1()
        .border_color(p.border)
        .cursor_pointer()
        .tab_index(0)
        .text_size(pt(13.))
        .hover(move |s| s.bg(hover))
        .active(move |s| s.bg(pressed))
        .child(canvas(move |b, _, _| probe.set(b), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
        .child(div().flex_1().min_w_0().truncate().child(label))
        .child(Icon::new(L::ChevronDown).size(px(14.)).text_color(p.text_secondary))
        .on_click(move |_, window, cx| {
            if just_closed(id, cx) {
                return;
            }
            let items = choices
                .iter()
                .map(|&(value, label)| {
                    let pick = pick.clone();
                    Item::Entry { icon: None, label: label.into(), danger: false, checked: value == current, run: Rc::new(move |w, cx| pick(value, w, cx)) }
                })
                .collect();
            let b = place.get();
            open(id, items, W, point(b.left(), b.bottom() + px(4.)), window, cx);
        })
}

#[cfg(test)]
mod tests {
    use super::place;
    use gpui_kit::{Bounds, point, px, size};

    #[test]
    fn menus_stay_on_the_screen() {
        let area = Bounds { origin: point(px(-1920.), px(0.)), size: size(px(1920.), px(1080.)) };
        let at = |x: f32, y: f32| place(point(px(x), px(y)), size(px(240.), px(300.)), area).origin;
        assert_eq!(at(-1000., 100.), point(px(-1000.), px(100.)));
        assert_eq!(at(-10., 1000.), point(px(-248.), px(700.)));
        assert_eq!(at(-3000., -50.), point(px(-1912.), px(8.)));
    }
}
