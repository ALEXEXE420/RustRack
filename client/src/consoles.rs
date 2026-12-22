//! Reiter „Konsole“: die Hauptkonsole (SSH) und je ein Tab für jeden Dienst, den RustRack angelegt hat, z. B. Spieleserver.

use crate::link::Link;
use crate::terminal::{Source, Terminal};
use crate::theme::Palette;
use crate::widgets::{Kind, ask, button, notice};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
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
    /// Shell in einem bestimmten Ordner, aus dem Reiter Dateien geöffnet
    Shell(u32),
    Service(String),
}

pub struct Consoles {
    link: Link,
    pub visible: bool,
    main: Option<Entity<Terminal>>,
    /// Dienste mit Konsole, alphabetisch, damit die Tabs ihren Platz behalten
    services: Vec<Service>,
    /// offene Dienst-Konsolen; sie laufen weiter, wenn man den Tab wechselt
    open: HashMap<String, Entity<Terminal>>,
    /// zusätzliche Shells: Nummer, Ordner, Konsole
    shells: Vec<(u32, String, Entity<Terminal>)>,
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
            Tab::Shell(n) => self.shells.iter().find(|s| s.0 == *n).map(|s| &s.2),
            Tab::Main => self.main.as_ref(),
        }
    }

    /// Neuer Tab mit einer Shell, die in `dir` beginnt
    pub fn open_shell(&mut self, dir: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.link.rights().console {
            return;
        }
        let n = self.next_shell;
        self.next_shell += 1;
        let t = cx.new(|cx| Terminal::new_in(self.link.clone(), Source::Shell, Some(dir.clone()), window, cx));
        self.shells.push((n, dir, t));
        self.select(Tab::Shell(n), window, cx);
    }

    fn close_shell(&mut self, n: u32, window: &mut Window, cx: &mut Context<Self>) {
        // Die Sitzung endet, sobald niemand mehr die Konsole hält
        self.shells.retain(|s| s.0 != n);
        if self.active == Tab::Shell(n) {
            let next = self.shells.last().map(|s| Tab::Shell(s.0)).unwrap_or(Tab::Main);
            self.select(next, window, cx);
        }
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
        let p = Palette::new(cx.theme().mode.is_dark(), true);
        let main = self.main.is_some().then(|| (Tab::Main, SharedString::from("Hauptkonsole"), None));
        let shells = self.shells.iter().map(|(n, dir, _)| {
            let name = if dir == "/" { "/" } else { dir.trim_end_matches('/').rsplit('/').next().unwrap_or(dir) };
            (Tab::Shell(*n), SharedString::from(name.to_string()), None)
        });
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
                    .text_size(px(12.5))
                    .when(on, |d| d.bg(p.tile_bg))
                    .when(!on, |d| d.text_color(p.text_secondary).hover(move |s| s.bg(hover)))
                    .map(|d| match (dot, shell) {
                        (Some(c), _) => d.child(div().size(px(8.)).rounded_full().bg(c)),
                        (None, Some(_)) => d.child(Icon::new(L::Folder).size(px(14.))),
                        (None, None) => d.child(Icon::new(L::SquareTerminal).size(px(14.))),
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
        let hint = |t: &'static str| div().text_size(px(12.)).text_color(p.text_tertiary).child(t);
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
                    .when(show_hint, |d| {
                        d.child(hint("Server, die du unter „Autostart → Neuer Dienst“ anlegst, bekommen hier einen eigenen Tab.").pl(px(8.)))
                    }),
            )
            .children(self.error.clone().map(|e| div().px(px(18.)).py(px(6.)).child(notice(L::TriangleAlert, p.danger, e, &p))))
            .child(div().flex_1().min_h_0().children(self.current().cloned()))
            .children(stopped.map(|unit| {
                let label = if self.starting { "Startet …" } else { "Starten" };
                h_flex()
                    .px(px(18.))
                    .pb(px(12.))
                    .gap(px(12.))
                    .child(div().flex_1().text_size(px(13.)).text_color(p.text_secondary).child("Dieser Server läuft gerade nicht."))
                    .child(button("start", Some(L::Play), label, Kind::Primary, !self.starting, &p).when(!self.starting, |d| {
                        d.on_click(cx.listener(move |this, _, window, cx| this.start(unit.clone(), window, cx)))
                    }))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::{Rights, Scope, Service, with_console};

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
