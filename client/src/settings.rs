//! Einstellungen „Aussehen“ und „Sprache“. Karten, Regler und Vorgaben folgen den Einstellungen von rustyfiles (MIT, Özer Güzel).

use crate::app::App;
use crate::lang::{Lang, t};
use crate::look::{self, GLASS_DEFAULT, Look, Material, MenuMaterial, Mode};
use crate::menu::dropdown;
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, button, card, switch, title};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::cell::Cell;
use std::rc::Rc;

const TRACK: f32 = 210.;
const THUMB: f32 = 18.;

/// Welcher Regler gerade gezogen wird
#[derive(Clone)]
struct Dragged(usize);
struct Nothing;
impl Render for Nothing {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Der Wert unter dem Zeiger; die Mitte des Knopfs läuft von einem halben Knopf vor dem linken bis vor den rechten Rand.
fn value_at(x: f32, left: f32, width: f32) -> u8 {
    (((x - left - THUMB / 2.0) / (width - THUMB).max(1.0)).clamp(0.0, 1.0) * 100.0).round() as u8
}

/// Pfeiltasten: 1, mit Umschalt oder Bild auf/ab: 10
fn value_by_key(v: u8, key: &str, shift: bool) -> Option<u8> {
    let step = if shift { 10 } else { 1 };
    Some(match key {
        "left" | "down" => v.saturating_sub(step),
        "right" | "up" => (v + step).min(100),
        "pagedown" => v.saturating_sub(10),
        "pageup" => (v + 10).min(100),
        "home" => 0,
        "end" => 100,
        _ => return None,
    })
}

fn row(name: &'static str, about: Option<&'static str>, control: impl IntoElement, p: &Palette) -> Div {
    h_flex()
        .gap(px(16.))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(div().text_size(pt(13.)).child(name))
                .children(about.map(|a| div().text_size(pt(12.)).text_color(p.text_secondary).child(a))),
        )
        .child(control)
}

impl App {
    /// Ändert das Aussehen und zeigt es gleich in allen Fenstern.
    fn change_look(&mut self, f: impl FnOnce(&mut Look), window: &mut Window, cx: &mut Context<Self>) {
        let mut l = look::get();
        f(&mut l);
        if l == look::get() {
            return;
        }
        look::set(l);
        self.apply_look(window, cx);
        // Ein gezogener Regler ändert den Wert oft; geschrieben wird erst, wenn Ruhe ist
        self.look_changes += 1;
        let n = self.look_changes;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
            let _ = this.update(cx, |app, _| {
                if app.look_changes == n {
                    look::save();
                }
            });
        })
        .detach();
    }

    fn choice<T: Copy + PartialEq + 'static>(
        &self,
        id: &'static str,
        current: T,
        choices: Vec<(T, &'static str)>,
        set: fn(&mut Look, T),
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let me = cx.entity().downgrade();
        dropdown(id, current, choices, p, move |v, window, cx| {
            let _ = me.update(cx, |app, cx| app.change_look(|l| set(l, v), window, cx));
        })
        .into_any_element()
    }

    fn slider(&self, i: usize, value: u8, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let place = Rc::new(Cell::new(Bounds::<Pixels>::default()));
        let (probe, at_down, at_drag) = (place.clone(), place.clone(), place);
        let at = |b: &Cell<Bounds<Pixels>>, x: Pixels| value_at(f32::from(x), f32::from(b.get().left()), f32::from(b.get().size.width));
        let share = f32::from(value) / 100.0;
        let accent = p.accent;
        div()
            .id(("glass-slider", i))
            .relative()
            .w(px(TRACK))
            .h(px(24.))
            .flex_shrink_0()
            .cursor_pointer()
            .rounded(px(12.))
            .border_1()
            .border_color(transparent_black())
            .track_focus(&self.sliders[i])
            .focus(move |s| s.border_color(accent))
            .child(canvas(move |b, _, _| probe.set(b), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
            .child(
                div()
                    .absolute()
                    .left(px(THUMB / 2.0))
                    .right(px(THUMB / 2.0))
                    .top(px(9.))
                    .h(px(4.))
                    .rounded_full()
                    .bg(p.text.opacity(0.16))
                    .child(div().h_full().rounded_full().bg(p.accent).w(relative(share))),
            )
            .child(
                div().absolute().top(px(2.)).left_0().right(px(THUMB)).h(px(THUMB)).child(
                    div()
                        .absolute()
                        .top_0()
                        .left(relative(share))
                        .size(px(THUMB))
                        .rounded_full()
                        .bg(p.card_bg)
                        .border_1()
                        .border_color(p.border)
                        .shadow_sm()
                        .child(div().m(px(4.)).size(px(8.)).rounded_full().bg(p.accent)),
                ),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |app, e: &MouseDownEvent, window, cx| {
                    window.focus(&app.sliders[i], cx);
                    let v = at(&at_down, e.position.x);
                    app.change_look(|l| l.glass[i] = v, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_drag(Dragged(i), |_, _, _, cx| cx.new(|_| Nothing))
            .on_drag_move(cx.listener(move |app, e: &DragMoveEvent<Dragged>, window, cx| {
                if e.drag(cx).0 == i {
                    let v = at(&at_drag, e.event.position.x);
                    app.change_look(|l| l.glass[i] = v, window, cx);
                }
            }))
            .on_key_down(cx.listener(move |app, e: &KeyDownEvent, window, cx| {
                if let Some(v) = value_by_key(look::get().glass[i], &e.keystroke.key, e.keystroke.modifiers.shift) {
                    app.change_look(|l| l.glass[i] = v, window, cx);
                    cx.stop_propagation();
                }
            }))
    }

    pub fn look_view(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let l = look::get();
        let modes = vec![(Mode::System, t("Wie Windows")), (Mode::Light, t("Hell")), (Mode::Dark, t("Dunkel")), (Mode::Black, t("Schwarz (OLED)"))];
        // Vor Windows 11 22H2 gibt es weder Mica noch Acryl
        let (mut materials, mut menus) = (vec![], vec![(MenuMaterial::Automatic, t("Automatisch"))]);
        if look::materials() {
            materials.extend([(Material::Mica, "Mica"), (Material::MicaAlt, "Mica Alt"), (Material::Acrylic, t("Acryl"))]);
            menus.extend([(MenuMaterial::Mica, "Mica"), (MenuMaterial::MicaAlt, "Mica Alt"), (MenuMaterial::Acrylic, t("Acryl"))]);
        }
        materials.push((Material::Solid, t("Einfarbig")));
        menus.push((MenuMaterial::Solid, t("Einfarbig")));
        if cfg!(windows) {
            materials.push((Material::Glass, "HyperGlass"));
            menus.push((MenuMaterial::Glass, "HyperGlass"));
        }
        let material = if materials.iter().any(|m| m.0 == l.material) { l.material } else { Material::Solid };
        let menu = if menus.iter().any(|m| m.0 == l.menu) { l.menu } else { MenuMaterial::Automatic };
        let about = match material {
            _ if l.mode == Mode::Black => Some(t("Schwarz ist immer deckend: Das Material ist erst in einem anderen Modus zu sehen.")),
            Material::Glass if self.glass.failed() => Some(t("Das Glas ließ sich auf diesem PC nicht starten, das Fenster bleibt einfarbig.")),
            Material::Glass => Some(t("HyperGlass bricht das Bild hinter dem Fenster wie echtes Glas. Das braucht mehr Grafikleistung und Akku als Mica.")),
            Material::Mica | Material::MicaAlt => Some(t("Mica nimmt den Farbton des Desktops an, Mica Alt etwas kräftiger.")),
            _ => None,
        };
        // Sprachen heißen in jeder Sprache gleich, damit man seine immer findet
        let langs = vec![(Lang::System, t("Wie Windows")), (Lang::German, "Deutsch"), (Lang::English, "English")];
        card(p)
            .child(title(t("Aussehen")))
            .child(row(t("Sprache"), None, self.choice("lang", l.lang, langs, |l, v| l.lang = v, p, cx), p))
            .child(row(t("Modus"), None, self.choice("mode", l.mode, modes, |l, v| l.mode = v, p, cx), p))
            .child(row(t("Hintergrundmaterial"), about, self.choice("material", material, materials, |l, v| l.material = v, p, cx), p))
            .child(row(
                t("Material der Pop-up-Menüs"),
                Some(t("Gilt für Rechtsklick-Menüs und Auswahllisten.")),
                self.choice("menu-material", menu, menus, |l, v| l.menu = v, p, cx),
                p,
            ))
    }

    /// Nur zu sehen, solange irgendwo Glas gewählt ist
    pub fn glass_view(&self, p: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        let l = look::get();
        if !l.wants_glass() && !l.menu_material(false).0 {
            return None;
        }
        let names = [
            (t("Unschärfe"), t("Ganz links ist das Glas klar.")),
            (t("Tönung"), t("Wie stark der Modus das Bild dahinter einfärbt.")),
            (t("Brechung am Rand"), t("Wie stark die Ränder das Bild verbiegen.")),
            (t("Farbsättigung"), t("Wie kräftig die Farben durchscheinen.")),
            (t("Schleier"), t("Deckkraft der Flächen über dem Glas. Ganz links ist Schrift schwerer zu lesen.")),
        ];
        let sliders: Vec<_> = names
            .into_iter()
            .enumerate()
            .map(|(i, (name, about))| {
                let control = h_flex()
                    .gap(px(10.))
                    .child(self.slider(i, l.glass[i], p, cx))
                    .child(div().w(px(28.)).flex_shrink_0().text_right().text_size(pt(12.5)).text_color(p.text_secondary).child(l.glass[i].to_string()));
                row(name, Some(about), control, p)
            })
            .collect();
        let toggle = |id: &'static str, on: bool, f: fn(&mut Look)| switch(id, on, p).on_click(cx.listener(move |app, _, window, cx| app.change_look(f, window, cx)));
        let flat = toggle("glass-flat", l.flat_maximized, |l| l.flat_maximized = !l.flat_maximized);
        let freeze = toggle("glass-freeze", l.freeze_behind, |l| l.freeze_behind = !l.freeze_behind);
        let changed = l.glass != GLASS_DEFAULT;
        Some(
            card(p)
                .child(
                    h_flex().child(div().flex_1().min_w_0().child(title(t("HyperGlass-Einstellungen")))).child(
                        button("glass-reset", None, t("Zurücksetzen"), Kind::Plain, changed, p)
                            .when(changed, |d| d.on_click(cx.listener(|app, _, window, cx| app.change_look(|l| l.glass = GLASS_DEFAULT, window, cx)))),
                    ),
                )
                .children(sliders)
                .child(row(t("Keine Brechung bei maximiertem Fenster"), None, flat, p))
                .child(row(t("Glas anhalten, wenn RustRack im Hintergrund ist"), None, freeze, p)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{value_at, value_by_key};

    #[test]
    fn slider_values() {
        assert_eq!([value_at(0., 100., 210.), value_at(109., 100., 210.), value_at(205., 100., 210.), value_at(900., 100., 210.)], [0, 0, 50, 100]);
        assert_eq!((value_by_key(95, "right", true), value_by_key(0, "left", false), value_by_key(5, "a", false)), (Some(100), Some(0), None));
    }
}
