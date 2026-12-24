//! Reiter „Konsole“: eine oder mehrere Hauptkonsolen (SSH) und je ein Tab für jeden Dienst, den RustRack angelegt hat, z. B. Spieleserver.

use crate::lang::{t, tr};
use crate::tf;
use crate::link::Link;
use crate::terminal::{Source, Terminal};
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, ask, button, notice};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rustrack_shared::rights::{Rights, Scope};
use rustrack_shared::services::{Action, Service};
use rustrack_shared::{Op, Reply};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Clone, PartialEq)]
enum Tab {
    Main,
    /// Weitere Hauptkonsole oder Shell in einem Ordner, aus dem Reiter Dateien geöffnet
    Shell(u32),
    Service(String),
}

/// SSH-Server erlauben je Verbindung meist zehn Sitzungen. Der Rest bleibt für Agent, Dateien, Übertragungen und Bildschirm.
const MAX_OPEN: usize = 5;

/// Eine zusätzliche Shell
struct Shell {
    n: u32,
    /// `None`: weitere Hauptkonsole, mit ihrer Nummer im Namen
    dir: Option<String>,
    number: u32,
    term: Entity<Terminal>,
}

/// Kleinste freie Nummer ab 2: Die erste Hauptkonsole hat keine.
fn free_number(used: &[u32]) -> u32 {
    (2..).find(|n| !used.contains(n)).unwrap_or(2)
}

pub struct Consoles {
    link: Link,
    pub visible: bool,
    main: Option<Entity<Terminal>>,
    /// Dienste mit Konsole, alphabetisch, damit die Tabs ihren Platz behalten
    services: Vec<Service>,
    /// offene Dienst-Konsolen; sie laufen weiter, wenn man den Tab wechselt
    open: HashMap<String, Entity<Terminal>>,
    shells: Vec<Shell>,
    next_shell: u32,
    active: Tab,
    loaded: bool,
    starting: bool,
    error: Option<SharedString>,
}

/// Ob es für diesen Account überhaupt eine Konsole gibt
pub fn available(link: &Link) -> bool {
    let r = link.rights();
    r.console || has_services(link)
}

fn has_services(link: &Link) -> bool {
    link.agent().is_some() && link.rights().services != Scope::None
}

fn with_console(all: Vec<Service>, rights: &Rights) -> Vec<Service> {
    let mut v: Vec<_> = all.into_iter().filter(|s| s.own() && rights.services.allows(&s.unit)).collect();
    v.sort_by_key(|s| s.label().to_lowercase());
    v
}

impl Consoles {
    pub fn new(link: Link, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let main = link.rights().console.then(|| cx.new(|cx| Terminal::new(link.clone(), Source::Shell, window, cx)));
        if has_services(&link) {
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    if this.update_in(cx, |s, window, cx| if s.visible { s.refresh(window, cx) }).is_err() {
                        break;
                    }
                    cx.background_executor().timer(Duration::from_secs(3)).await;
                }
            })
            .detach();
        }
        Consoles {
            link,
            visible: true,
            main,
            services: vec![],
            open: HashMap::new(),
            shells: vec![],
            next_shell: 1,
            active: Tab::Main,
            loaded: false,
            starting: false,
            error: None,
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        ask(&self.link, Op::Services, window, cx, |this: &mut Self, r, window, cx| {
            match r {
                Ok(Reply::Services(all)) => this.set_services(with_console(all, this.link.rights()), window, cx),
                Err(e) => this.error = Some(e.into()),
                _ => {}
            }
            this.loaded = true;
        });
    }

    fn set_services(&mut self, services: Vec<Service>, window: &mut Window, cx: &mut Context<Self>) {
        self.services = services;
        self.open.retain(|unit, _| self.services.iter().any(|s| s.unit == *unit));
        for s in &self.services {
            if let Some(t) = self.open.get(&s.unit) {
                // Startet ein Dienst neu, verbindet sich seine Konsole von selbst wieder
                t.update(cx, |t, cx| t.service_pid(s.pid, cx));
            }
        }
        let gone = matches!(&self.active, Tab::Service(u) if !self.open.contains_key(u));
        if gone || self.active == Tab::Main && self.main.is_none() {
            self.active = Tab::Main;
            let first = if self.main.is_some() { None } else { self.services.first().map(|s| s.unit.clone()) };
            if let Some(unit) = first {
                self.select(Tab::Service(unit), window, cx);
            }
        }
    }

    fn select(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        if let Tab::Service(unit) = &tab
            && !self.open.contains_key(unit)
        {
            if !self.make_room() {
                self.focus(window, cx);
                cx.notify();
                return;
            }
            let pid = self.services.iter().find(|s| s.unit == *unit).map_or(0, |s| s.pid);
            let t = cx.new(|cx| Terminal::new(self.link.clone(), Source::Service { unit: unit.clone(), pid }, window, cx));
            self.open.insert(unit.clone(), t);
        }
        self.active = tab;
        self.focus(window, cx);
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.current() {
            t.read(cx).focus_handle().focus(window, cx);
        }
    }

    fn current(&self) -> Option<&Entity<Terminal>> {
        match &self.active {
            Tab::Service(unit) => self.open.get(unit),
            Tab::Shell(n) => self.shells.iter().find(|s| s.n == *n).map(|s| &s.term),
            Tab::Main => self.main.as_ref(),
        }
    }

    /// Schließt offene Dienst-Konsolen, wenn es zu viele werden: Ihren Verlauf hat der Server, beim nächsten Klick ist
    /// alles wieder da. Falsch, wenn trotzdem kein Platz ist.
    fn make_room(&mut self) -> bool {
        let shells = usize::from(self.main.is_some()) + self.shells.len();
        if shells >= MAX_OPEN {
            self.error = Some(t("Mehr Konsolen gleichzeitig gehen nicht. Schließe zuerst eine mit dem X.").into());
            return false;
        }
        while shells + self.open.len() >= MAX_OPEN {
            // Die sichtbare zuletzt; auch sie darf weg, denn gleich ist ein anderer Tab vorn
            let hidden = self.open.keys().find(|u| self.active != Tab::Service(u.to_string()));
            let Some(unit) = hidden.or(self.open.keys().next()).cloned() else { break };
            self.open.remove(&unit);
        }
        true
    }

    /// Neuer Tab mit einer Shell: in `dir`, sonst eine weitere Hauptkonsole
    pub fn open_shell(&mut self, dir: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.link.rights().console {
            return;
        }
        if !self.make_room() {
            self.focus(window, cx);
            cx.notify();
            return;
        }
        let n = self.next_shell;
        self.next_shell += 1;
        let term = cx.new(|cx| Terminal::new_in(self.link.clone(), Source::Shell, dir.clone(), window, cx));
        let number = if dir.is_none() { free_number(&self.shells.iter().map(|s| s.number).collect::<Vec<_>>()) } else { 0 };
        self.shells.push(Shell { n, dir, number, term });
        self.select(Tab::Shell(n), window, cx);
    }

    fn close_shell(&mut self, n: u32, window: &mut Window, cx: &mut Context<Self>) {
        // Die Sitzung endet, sobald niemand mehr die Konsole hält
        self.error = None;
        self.shells.retain(|s| s.n != n);
        if self.active == Tab::Shell(n) {
            let next = self.shells.last().map(|s| Tab::Shell(s.n)).unwrap_or(Tab::Main);
            self.select(next, window, cx);
        }
        self.focus(window, cx);
        cx.notify();
    }

    fn start(&mut self, unit: String, window: &mut Window, cx: &mut Context<Self>) {
        (self.starting, self.error) = (true, None);
        ask(&self.link, Op::ServiceAction { unit, action: Action::Start }, window, cx, |this: &mut Self, r, window, cx| {
            this.starting = false;
            if let Err(e) = r {
                this.error = Some(e.into());
            }
            this.refresh(window, cx);
            this.focus(window, cx);
        });
        cx.notify();
    }
}

impl Render for Consoles {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let main = self.main.is_some().then(|| (Tab::Main, SharedString::from(t("Hauptkonsole")), None));
        let shells = self.shells.iter().map(|s| {
            let name = match s.dir.as_deref() {
                None => tf!("Hauptkonsole {}", s.number),
                Some("/") => "/".into(),
                Some(dir) => dir.trim_end_matches('/').rsplit('/').next().unwrap_or(dir).to_string(),
            };
            (Tab::Shell(s.n), SharedString::from(name), None)
        });
        let folders: Vec<u32> = self.shells.iter().filter(|s| s.dir.is_some()).map(|s| s.n).collect();
        let services = self.services.iter().map(|s| {
            let dot = match s.active.as_str() {
                "active" => p.ok,
                "failed" => p.danger,
                "activating" | "reloading" | "deactivating" => p.warn,
                _ => p.text.opacity(0.25),
            };
            (Tab::Service(s.unit.clone()), SharedString::from(s.label().to_string()), Some(dot))
        });
        let tabs: Vec<_> = main
            .into_iter()
            .chain(shells)
            .chain(services)
            .enumerate()
            .map(|(i, (tab, label, dot))| {
                let (on, hover) = (tab == self.active, p.hover);
                let shell = if let Tab::Shell(n) = tab { Some(n) } else { None };
                h_flex()
                    .id(("console-tab", i))
                    .h(px(28.))
                    .px(px(12.))
                    .gap(px(7.))
                    .flex_shrink_0()
                    .rounded(px(9.))
                    .border_1()
                    .border_color(if on { p.border } else { transparent_black() })
                    .cursor_pointer()
                    .tab_index(0)
                    .text_size(pt(12.5))
                    .when(on, |d| d.bg(p.tile_bg))
                    .when(!on, |d| d.text_color(p.text_secondary).hover(move |s| s.bg(hover)))
                    .map(|d| match (dot, shell) {
                        (Some(c), _) => d.child(div().size(px(8.)).rounded_full().bg(c)),
                        (None, Some(n)) if folders.contains(&n) => d.child(Icon::new(L::Folder).size(px(14.))),
                        (None, _) => d.child(Icon::new(L::SquareTerminal).size(px(14.))),
                    })
                    .child(label)
                    .when_some(shell, |d, n| {
                        d.pr(px(6.)).child(
                            div()
                                .id(("close-shell", n as usize))
                                .flex()
                                .size(px(18.))
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .hover(move |s| s.bg(hover))
                                .child(Icon::new(L::X).size(px(12.)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.close_shell(n, window, cx);
                                })),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| this.select(tab.clone(), window, cx)))
            })
            .collect();
        let stopped = match &self.active {
            Tab::Service(a) => self.services.iter().find(|s| s.unit == *a && !s.running()).map(|s| s.unit.clone()),
            _ => None,
        };
        let hint = |t: &'static str| div().text_size(pt(12.)).text_color(p.text_tertiary).child(t);
        let show_hint = self.loaded && self.services.is_empty() && has_services(&self.link);
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_shrink_0()
                    .flex_wrap()
                    .px(px(18.))
                    .pt(px(10.))
                    .pb(px(4.))
                    .gap(px(4.))
                    .children(tabs)
                    .when(self.main.is_some(), |d| {
                        d.child(
                            button("new-console", Some(L::Plus), t("Neue Konsole"), Kind::Plain, true, &p)
                                .on_click(cx.listener(|this, _, window, cx| this.open_shell(None, window, cx))),
                        )
                    })
                    .when(show_hint, |d| {
                        d.child(hint("Server, die du unter „Autostart → Neuer Dienst“ anlegst, bekommen hier einen eigenen Tab.").pl(px(8.)))
                    }),
            )
            .children(self.error.clone().map(|e| div().px(px(18.)).py(px(6.)).child(notice(L::TriangleAlert, p.danger, tr(&e), &p))))
            .child(div().flex_1().min_h_0().children(self.current().cloned()))
            .children(stopped.map(|unit| {
                let label = if self.starting { t("Startet …") } else { t("Starten") };
                h_flex()
                    .px(px(18.))
                    .pb(px(12.))
                    .gap(px(12.))
                    .child(div().flex_1().text_size(pt(13.)).text_color(p.text_secondary).child(t("Dieser Server läuft gerade nicht.")))
                    .child(button("start", Some(L::Play), label, Kind::Primary, !self.starting, &p).when(!self.starting, |d| {
                        d.on_click(cx.listener(move |this, _, window, cx| this.start(unit.clone(), window, cx)))
                    }))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::{Rights, Scope, Service, free_number, with_console};

    #[test]
    fn closed_consoles_free_their_number() {
        assert_eq!((free_number(&[]), free_number(&[2, 3]), free_number(&[0, 3])), (2, 4, 2));
    }

    #[test]
    fn only_allowed_own_services_get_a_tab() {
        let all = ["ssh.service", "rustrack-app-Zomboid.service", "rustrack-app-mc.service", "rustrack-app-ark.service"];
        let names = |scope: Scope| {
            let all = all.iter().map(|u| Service { unit: u.to_string(), ..Default::default() }).collect();
            let v = with_console(all, &Rights { services: scope, ..Default::default() });
            v.iter().map(|s| s.label().to_string()).collect::<Vec<_>>()
        };
        assert_eq!(names(Scope::All), ["ark", "mc", "Zomboid"]);
        assert_eq!(names(Scope::Only(vec!["rustrack-app-mc".into(), "ssh".into()])), ["mc"]);
        assert!(names(Scope::None).is_empty());
    }
}
