//! Taskansicht eines verbundenen Servers.

use crate::lang::{english, t, tr};
use crate::tf;
use crate::format;
use crate::link::Link;
use crate::rows::{self, Key, Row, Sort};
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, ask, button, notice, switch};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rustrack_shared::{Op, SignalKind, Snapshot};
use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::time::Duration;

const HISTORY: usize = 60;
const ROW_H: f32 = 32.;
const TILE_H: f32 = 86.;
const COLS: [(Sort, &str, f32); 5] =
    [(Sort::Pid, "PID", 76.), (Sort::User, "User", 110.), (Sort::Cpu, "CPU", 84.), (Sort::Mem, "Arbeitsspeicher", 128.), (Sort::Threads, "Threads", 82.)];

/// Load Average der letzten Minute im Verhältnis zu den CPU-Kernen
#[derive(Debug, PartialEq)]
enum Level {
    Low,
    Medium,
    High,
    Over,
}

impl Level {
    /// None, solange noch keine Messwerte da sind
    fn of(load: f32, cores: usize) -> Option<Self> {
        if cores == 0 {
            return None;
        }
        let share = load / cores as f32;
        Some(if share < 0.5 {
            Self::Low
        } else if share < 0.8 {
            Self::Medium
        } else if share <= 1.0 {
            Self::High
        } else {
            Self::Over
        })
    }
}

struct Confirm {
    name: String,
    members: Vec<Key>,
    signal: SignalKind,
}

pub struct Tasks {
    link: Link,
    /// Sprache, in der der Hinweis im Suchfeld gerade steht
    english: bool,
    snap: Snapshot,
    cpu_history: VecDeque<f32>,
    rows: Vec<Row>,
    search: Entity<InputState>,
    group: bool,
    expanded: HashSet<Key>,
    sort: Sort,
    desc: bool,
    selected: Option<Key>,
    confirm: Option<Confirm>,
    /// Laufende Aktionen
    pending: usize,
    error: Option<SharedString>,
    /// Antwortzeit der SSH-Verbindung; `None` = noch keine Messung oder keine Antwort
    ping: Option<Duration>,
    scroll: UniformListScrollHandle,
    _sub: Subscription,
}

/// Wie lange ein Paket zum Server und zurück braucht. Läuft gerade eine große Übertragung, wartet es mit in der Schlange.
async fn measure(link: Link) -> Option<Duration> {
    let start = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(5), link.ssh().send_ping()).await.ok()?.ok()?;
    Some(start.elapsed())
}

impl Tasks {
    pub fn new(link: Link, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Name, Befehl, User oder PID")));
        let _sub = cx.subscribe(&search, |this, _, ev: &InputEvent, cx| {
            if let InputEvent::Change = ev {
                this.rebuild(cx);
            }
        });
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(link) = this.read_with(cx, |t, _| t.link.clone()) else { break };
                let ping = link.spawn(measure).await.ok().flatten();
                if this.update(cx, |t, cx| { t.ping = ping; cx.notify(); }).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        })
        .detach();
        Tasks {
            link,
            snap: Snapshot::default(),
            cpu_history: VecDeque::new(),
            rows: Vec::new(),
            english: english(),
            search,
            group: true,
            expanded: HashSet::new(),
            sort: Sort::Cpu,
            desc: true,
            selected: None,
            confirm: None,
            pending: 0,
            error: None,
            ping: None,
            scroll: UniformListScrollHandle::new(),
            _sub,
        }
    }

    pub fn set_snapshot(&mut self, snap: Snapshot, cx: &mut Context<Self>) {
        self.cpu_history.push_back(snap.cpu_pct);
        if self.cpu_history.len() > HISTORY {
            self.cpu_history.pop_front();
        }
        self.snap = snap;
        self.rebuild(cx);
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let needle = self.search.read(cx).value();
        self.rows = rows::build(&self.snap.procs, &needle, self.group, &self.expanded, self.sort, self.desc);
        if !self.rows.iter().any(|r| Some(r.key) == self.selected) {
            self.selected = None;
        }
        cx.notify();
    }

    fn ask(&mut self, signal: SignalKind, cx: &mut Context<Self>) {
        let row = self.rows.iter().find(|r| Some(r.key) == self.selected);
        self.confirm = row.map(|r| Confirm { name: r.name.clone(), members: r.members.clone(), signal });
        self.error = None;
        cx.notify();
    }

    fn run_confirmed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.confirm.take() else { return };
        for (pid, start) in c.members {
            self.pending += 1;
            let name = format!("{} ({pid})", c.name);
            ask(&self.link, Op::Signal { pid, start, signal: c.signal }, window, cx, move |this: &mut Self, r, _, _| {
                this.pending -= 1;
                if let Err(e) = r {
                    this.error = Some(tf!("{} wurde nicht beendet. {}", name, tr(&e)).into());
                }
            });
        }
        cx.notify();
    }

    fn tile(&self, icon: L, title: &'static str, value: String, detail: String, share: Option<f32>, p: &Palette) -> Div {
        let bar = div().h(px(4.)).w_full().rounded_full().when_some(share, |d, s| {
            d.bg(p.text.opacity(0.1)).child(div().h_full().rounded_full().bg(p.accent).w(relative(s.clamp(0.0, 1.0))))
        });
        self.tile_with(icon, title, value, detail, bar, p)
    }

    fn tile_with(&self, icon: L, title: &'static str, value: String, detail: String, bottom: impl IntoElement, p: &Palette) -> Div {
        v_flex()
            .flex_1()
            .min_w_0()
            .h(px(TILE_H))
            .px(px(14.))
            .py(px(10.))
            .justify_between()
            .rounded(px(14.))
            .bg(p.tile_bg)
            .border_1()
            .border_color(p.border)
            .child(h_flex().gap(px(6.)).text_size(pt(12.)).text_color(p.text_secondary).child(Icon::new(icon).size(px(14.))).child(title))
            .child(
                h_flex()
                    .items_baseline()
                    .gap(px(8.))
                    .child(div().flex_shrink_0().text_size(pt(19.)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(value)))
                    .child(div().min_w_0().truncate().text_size(pt(11.5)).text_color(p.text_tertiary).child(SharedString::from(detail))),
            )
            .child(bottom)
    }

    /// CPU mit der Auslastung in Worten; die drei Linux-Werte stehen im Tooltip
    fn cpu_tile(&self, p: &Palette) -> Stateful<Div> {
        let (load, cores) = (self.snap.load, self.snap.cores_pct.len());
        let level = Level::of(load[0], cores);
        let (text, color) = match level {
            None => (t("Auslastung: –"), p.text.opacity(0.25)),
            Some(Level::Low) => (t("Auslastung: niedrig"), p.ok),
            Some(Level::Medium) => (t("Auslastung: mittel"), p.ok),
            Some(Level::High) => (t("Auslastung: hoch"), p.warn),
            Some(Level::Over) => (t("Auslastung: überlastet"), p.danger),
        };
        let bottom = h_flex()
            .h(px(12.))
            .gap(px(6.))
            .text_size(pt(11.5))
            .text_color(p.text_tertiary)
            .child(div().size(px(7.)).rounded_full().bg(color))
            .child(text);
        self.tile_with(L::Cpu, "CPU", format::pct(self.snap.cpu_pct), tf!("{} Kerne", cores), bottom, p)
            .relative()
            .overflow_hidden()
            .child(self.history(p))
            .id("cpu-tile")
            .when(level.is_some(), |d| {
                d.tooltip(move |window, cx| {
                    Tooltip::element(move |_, _| {
                        let row = |label: &'static str, v: f32| {
                            h_flex().gap(px(16.)).justify_between().child(label).child(SharedString::from(format::dec(f64::from(v), 2)))
                        };
                        v_flex()
                            .gap(px(2.))
                            .child(t("Prozesse, die rechnen oder warten (Durchschnitt)"))
                            .child(row(t("Letzte Minute"), load[0]))
                            .child(row(t("Letzte 5 Minuten"), load[1]))
                            .child(row(t("Letzte 15 Minuten"), load[2]))
                            .child(SharedString::from(tf!("Voll ausgelastet ab etwa {}", cores)))
                    })
                    .build(window, cx)
                })
            })
    }

    /// Netzwerk mit Ping unten, wo andere Kacheln ihren Balken haben
    fn net_tile(&self, p: &Palette) -> Div {
        let s = &self.snap;
        let (text, color) = match self.ping {
            None => ("Ping –".to_string(), p.text.opacity(0.25)),
            Some(d) => {
                let ms = d.as_secs_f64() * 1000.;
                let text = if ms < 10. { format!("Ping {} ms", format::dec(ms, 1)) } else { format!("Ping {ms:.0} ms") };
                (text, if ms < 80. { p.ok } else if ms < 200. { p.warn } else { p.danger })
            }
        };
        let ping = h_flex()
            .h(px(12.))
            .gap(px(6.))
            .text_size(pt(11.5))
            .text_color(p.text_tertiary)
            .child(div().size(px(7.)).rounded_full().bg(color))
            .child(SharedString::from(text));
        self.tile_with(L::Network, t("Netzwerk"), format!("↓ {}", format::rate(s.net_down_bps)), format!("↑ {}", format::rate(s.net_up_bps)), ping, p)
    }

    /// CPU-Verlauf der letzten Minute als Balken im Hintergrund der Kachel
    fn history(&self, p: &Palette) -> Div {
        let missing = HISTORY - self.cpu_history.len();
        let values = std::iter::repeat_n(0.0, missing).chain(self.cpu_history.iter().copied());
        h_flex()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(TILE_H))
            .items_end()
            .children(values.map(|v: f32| div().flex_1().h(relative(v / 100.0)).bg(p.accent.opacity(0.20))))
    }

    fn header_cell(&self, sort: Sort, label: &'static str, p: &Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let (active, hover) = (self.sort == sort, p.hover);
        h_flex()
            .id(label)
            .h_full()
            .px(px(10.))
            .gap(px(4.))
            .cursor_pointer()
            .text_color(if active { p.accent } else { p.text_secondary })
            .hover(move |s| s.bg(hover))
            .child(t(label))
            .when(active, |d| d.child(Icon::new(if self.desc { L::ChevronDown } else { L::ChevronUp }).size(px(12.))))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.sort == sort {
                    this.desc = !this.desc;
                } else {
                    this.sort = sort;
                    // Texte von A an, Messwerte vom größten an
                    this.desc = !matches!(sort, Sort::Name | Sort::User | Sort::Pid);
                }
                this.rebuild(cx);
            }))
    }

    fn header(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let name = self.header_cell(Sort::Name, "Name", p, cx).flex_1().min_w_0().pl(px(30.));
        let mut h = h_flex().h(px(30.)).flex_shrink_0().px(px(8.)).text_size(pt(12.)).border_b_1().border_color(p.border).child(name);
        for (sort, label, w) in COLS {
            h = h.child(self.header_cell(sort, label, p, cx).w(px(w)).flex_shrink_0().when(sort != Sort::User, |d| d.justify_end()));
        }
        h
    }

    fn render_rows(&mut self, range: Range<usize>, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mem_total = self.snap.mem_total.max(1) as f32;
        let mut out = Vec::with_capacity(range.len());
        for i in range {
            let Some(r) = self.rows.get(i) else { break };
            let (key, selected, hover, group) = (r.key, Some(r.key) == self.selected, p.hover, r.members.len() > 1);
            let cell = |text: String, w: f32, heat: Hsla| {
                h_flex().h_full().w(px(w)).px(px(10.)).flex_shrink_0().justify_end().bg(heat).child(SharedString::from(text))
            };
            let name = if group { format!("{} ({})", r.name, r.members.len()) } else { r.name.clone() };
            let arrow = div().id(("open", i)).flex().size(px(22.)).flex_shrink_0().items_center().justify_center().when(group, |d| {
                d.cursor_pointer()
                    .child(Icon::new(if r.expanded { L::ChevronDown } else { L::ChevronRight }).size(px(13.)).text_color(p.text_secondary))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if !this.expanded.remove(&key) {
                            this.expanded.insert(key);
                        }
                        this.rebuild(cx);
                    }))
            });
            out.push(
                h_flex()
                    .id(("row", i))
                    .h(px(ROW_H))
                    .w_full()
                    .rounded(px(8.))
                    .overflow_hidden()
                    .text_size(pt(13.))
                    .when(selected, |d| d.bg(p.selection))
                    .when(!selected, |d| d.hover(move |s| s.bg(hover)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = Some(key);
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .pl(px(if r.child { 26. } else { 4. }))
                            .gap(px(4.))
                            .child(arrow)
                            .child(div().flex_shrink_0().child(SharedString::from(name)))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .pl(px(6.))
                                    .text_size(pt(11.5))
                                    .text_color(p.text_tertiary)
                                    .child(SharedString::from(r.command.clone())),
                            ),
                    )
                    .child(cell(r.key.0.to_string(), COLS[0].2, transparent_black()).text_color(p.text_secondary))
                    .child(
                        h_flex()
                            .h_full()
                            .w(px(COLS[1].2))
                            .px(px(10.))
                            .flex_shrink_0()
                            .child(div().truncate().text_color(p.text_secondary).child(SharedString::from(r.user.clone()))),
                    )
                    .child(cell(format::pct(r.cpu), COLS[2].2, p.heat(r.cpu / 100.0)))
                    .child(cell(format::bytes(r.mem), COLS[3].2, p.heat(r.mem as f32 / mem_total)))
                    .child(cell(r.threads.to_string(), COLS[4].2, transparent_black()).text_color(p.text_secondary))
                    .into_any_element(),
            );
        }
        out
    }
}

impl Render for Tasks {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.english != english() {
            // Der Hinweis steht fest im Feld
            self.english = english();
            self.search.update(cx, |s, cx| s.set_placeholder(t("Name, Befehl, User oder PID"), window, cx));
        }
        let p = Palette::current(cx);
        let s = &self.snap;
        let mem_share = if s.mem_total == 0 { 0.0 } else { s.mem_used as f32 / s.mem_total as f32 };
        let swap = if s.swap_total > 0 { format!(" · +{} Swap", format::bytes(s.swap_used)) } else { String::new() };
        let tiles = h_flex()
            .flex_shrink_0()
            .gap(px(10.))
            .child(
                self.cpu_tile(&p),
            )
            .child(self.tile(
                L::MemoryStick,
                t("Arbeitsspeicher"),
                format::bytes(s.mem_used),
                format!("/ {}{swap}", format::bytes(s.mem_total)),
                Some(mem_share),
                &p,
            ))
            .child(self.net_tile(&p))
            .child(self.tile(
                L::Clock,
                t("Laufzeit"),
                format::uptime(s.uptime_s),
                String::new(),
                None,
                &p,
            ));
        let can_end = self.selected.is_some();
        let may_end = self.link.rights().kill;
        let bar = h_flex()
            .flex_shrink_0()
            .gap(px(10.))
            .child(div().w(px(270.)).child(Input::new(&self.search).prefix(Icon::new(L::Search).size(px(14.))).cleanable(true)))
            .child(switch("group", self.group, &p).on_click(cx.listener(|this, _, _, cx| {
                this.group = !this.group;
                this.rebuild(cx);
            })))
            .child(div().text_size(pt(13.)).child(t("Gruppieren")))
            .child(div().flex_1())
            .when(may_end, |d| d.child(
                button("end", Some(L::X), t("Task beenden"), Kind::Plain, can_end, &p)
                    .when(can_end, |d| d.on_click(cx.listener(|this, _, _, cx| this.ask(SignalKind::Terminate, cx)))),
            ).child(
                button("kill", None, t("Erzwingen"), Kind::Danger, can_end, &p)
                    .when(can_end, |d| d.on_click(cx.listener(|this, _, _, cx| this.ask(SignalKind::Kill, cx)))),
            ));
        let question = self.confirm.as_ref().map(|c| {
            let what = match c.members.as_slice() {
                [(pid, _)] => tf!("„{}“ (PID {})", c.name, pid),
                all => tf!("„{}“ mit {} Prozessen", c.name, all.len()),
            };
            let text = match c.signal {
                SignalKind::Terminate => tf!("{} beenden?", what),
                SignalKind::Kill => tf!("{} sofort beenden? Nicht gespeicherte Daten gehen verloren.", what),
            };
            notice(L::TriangleAlert, p.warn, text, &p)
                .items_center()
                .child(button("yes", None, t("Beenden"), Kind::Danger, true, &p).on_click(cx.listener(|this, _, window, cx| this.run_confirmed(window, cx))))
                .child(button("no", None, t("Abbrechen"), Kind::Plain, true, &p).on_click(cx.listener(|this, _, _, cx| {
                    this.confirm = None;
                    cx.notify();
                })))
        });
        let error = self.error.clone().map(|e| {
            notice(L::TriangleAlert, p.danger, tr(&e), &p).id("error").cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            }))
        });
        let count = s.procs.len();
        let footer = match self.pending {
            0 => tf!("{} Prozesse", count),
            n => tf!("{} Prozesse · {} werden beendet …", count, n),
        };
        let header = self.header(&p, cx);
        let table = if self.rows.is_empty() {
            let text = if count == 0 { t("Werte werden gelesen …") } else { t("Kein Prozess gefunden") };
            div().p(px(24.)).text_center().text_color(p.text_tertiary).child(text)
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list("procs", self.rows.len(), cx.processor(move |this, range, _, cx| this.render_rows(range, &p, cx)))
                        .track_scroll(&self.scroll)
                        .size_full()
                        .p(px(8.)),
                )
                .child(Scrollbar::vertical(&self.scroll).id("procs-scrollbar"))
        };
        v_flex()
            .size_full()
            .px(px(18.))
            .pt(px(12.))
            .gap(px(12.))
            .child(tiles)
            .child(bar)
            .children(question)
            .children(error)
            .child(v_flex().flex_1().min_h_0().child(header).child(table))
            .child(div().h(px(28.)).flex_shrink_0().text_size(pt(12.)).text_color(p.text_tertiary).child(SharedString::from(footer)))
    }
}

#[cfg(test)]
mod tests {
    use super::Level;

    #[test]
    fn load_depends_on_the_cores() {
        assert_eq!(Level::of(0.0, 0), None);
        assert_eq!(Level::of(1.5, 32), Some(Level::Low));
        assert_eq!(Level::of(1.5, 2), Some(Level::Medium));
        assert_eq!(Level::of(2.0, 2), Some(Level::High));
        assert_eq!(Level::of(2.1, 2), Some(Level::Over));
    }
}
