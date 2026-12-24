//! Reiter „Autostart“: Dienste ansehen und steuern, eigene Dienste (z. B. Spieleserver) anlegen, freigegebene Skripte starten.

use crate::lang::{english, t, tr};
use crate::tf;
use crate::connect::quote;
use crate::format;
use crate::link::Link;
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, ask, button, field, icon_button, label_switch, log_box, notice, switch, title};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rustrack_shared::services::{Action, Service, Spec};
use rustrack_shared::{Op, Reply};
use std::collections::HashSet;
use std::time::Duration;

const ROW_H: f32 = 46.;

/// Gruppen der Liste, in dieser Reihenfolge
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Group {
    On,
    Off,
    Fixed,
}

impl Group {
    const ALL: [Group; 3] = [Group::On, Group::Off, Group::Fixed];

    fn of(s: &Service) -> Group {
        match (s.can_toggle(), s.enabled()) {
            (false, _) => Group::Fixed,
            (_, true) => Group::On,
            _ => Group::Off,
        }
    }

    fn text(self) -> (&'static str, &'static str) {
        match self {
            Group::On => (t("Autostart an"), t("starten beim Hochfahren des Servers")),
            Group::Off => (t("Autostart aus"), t("lassen sich einschalten")),
            Group::Fixed => (t("Ohne Schalter"), t("startet das System bei Bedarf, oder sie sind gesperrt")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Row {
    Head(Group, usize),
    Service(usize),
}

/// Die Zeilen der Liste. Beim Suchen sind zugeklappte Gruppen offen, sonst bliebe ein Treffer unsichtbar.
fn layout(all: &[Service], needle: &str, closed: &HashSet<Group>) -> Vec<Row> {
    let hit = |s: &Service| needle.is_empty() || s.unit.to_lowercase().contains(needle) || s.description.to_lowercase().contains(needle);
    let mut rows = vec![];
    for g in Group::ALL {
        let found: Vec<usize> = (0..all.len()).filter(|i| Group::of(&all[*i]) == g && hit(&all[*i])).collect();
        if !found.is_empty() {
            rows.push(Row::Head(g, found.len()));
            if !needle.is_empty() || !closed.contains(&g) {
                rows.extend(found.into_iter().map(Row::Service));
            }
        }
    }
    rows
}

/// Warum ein Dienst keinen Schalter hat
fn fixed_state(state: &str) -> &str {
    match state {
        "static" => t("bei Bedarf"),
        "masked" | "masked-runtime" => t("gesperrt"),
        "indirect" => t("indirekt"),
        "generated" | "transient" => t("automatisch"),
        "alias" => t("Zweitname"),
        "" => "–",
        other => other,
    }
}

/// Vorschlag für einen Dienst, der diese Datei startet, und ein Hinweis, falls sie so noch nicht startet.
pub fn spec_for(dir: &str, file: &str, executable: bool, user: &str) -> (Spec, Option<String>) {
    let plain = file.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b));
    let path = if plain { format!("./{file}") } else { quote(&format!("./{file}")) };
    let (stem, end) = file.rsplit_once('.').filter(|(s, _)| !s.is_empty()).unwrap_or((file, ""));
    let with = match end.to_lowercase().as_str() {
        "jar" => "java -jar ",
        "py" => "python3 -u ",
        "js" | "mjs" | "cjs" => "node ",
        "sh" if !executable => "bash ",
        _ => "",
    };
    let hint = (with.is_empty() && !executable)
        .then(|| tf!("„{}“ ist nicht als ausführbar markiert und startet so vielleicht nicht. In der Hauptkonsole hilft: cd {} && chmod +x {}", file, quote(dir), path));
    // „start.sh“ sagt nichts aus, der Ordner darum meist schon
    let folder = dir.rsplit('/').next().unwrap_or("");
    let vague = ["start", "run", "server", "launch", "main", "index", "app"].iter().any(|v| stem.to_lowercase().starts_with(v));
    let clean = |s: &str| {
        let s: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).collect();
        s.trim_start_matches(['-', '_']).chars().take(40).collect::<String>().trim_end_matches('-').to_string()
    };
    let name = [if vague { folder } else { stem }, stem].map(clean).into_iter().find(|n| !n.is_empty()).unwrap_or_default();
    let spec = Spec { name, command: format!("{with}{path}"), folder: dir.into(), user: user.into(), restart: true, autostart: true, ..Default::default() };
    (spec, hint)
}

struct Form {
    /// Beim Bearbeiten liegt der Name fest: Er ist der Dateiname des Dienstes
    existing: bool,
    name: Entity<InputState>,
    description: Entity<InputState>,
    command: Entity<InputState>,
    folder: Entity<InputState>,
    user: Entity<InputState>,
    restart: bool,
    autostart: bool,
    start_now: bool,
    busy: bool,
    hint: Option<SharedString>,
    error: Option<SharedString>,
}

enum Page {
    List,
    Form(Form),
    Text { title: SharedString, text: SharedString },
}

#[derive(Clone)]
enum Confirm {
    Stop(String),
    Delete(String),
    Run(String),
}

pub struct Services {
    link: Link,
    /// Sprache, in der der Hinweis im Suchfeld gerade steht
    english: bool,
    all: Vec<Service>,
    shown: Vec<Row>,
    closed: HashSet<Group>,
    scripts: Vec<String>,
    loaded: bool,
    pub visible: bool,
    search: Entity<InputState>,
    pending: HashSet<String>,
    confirm: Option<Confirm>,
    page: Page,
    error: Option<SharedString>,
    scroll: UniformListScrollHandle,
    _sub: Subscription,
}

impl Services {
    pub fn new(link: Link, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Dienst suchen")));
        let _sub = cx.subscribe(&search, |this, _, ev: &InputEvent, cx| {
            if let InputEvent::Change = ev {
                this.filter(cx);
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            loop {
                if this.update_in(cx, |s, window, cx| if s.visible { s.refresh(window, cx) }).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(4)).await;
            }
        })
        .detach();
        if !link.rights().sudo.is_empty() {
            ask(&link, Op::SudoFiles, window, cx, |this: &mut Self, r, _, _| {
                if let Ok(Reply::Files(f)) = r {
                    this.scripts = f;
                }
            });
        }
        Services {
            link,
            all: vec![],
            shown: vec![],
            closed: HashSet::new(),
            scripts: vec![],
            loaded: false,
            visible: true,
            english: english(),
            search,
            pending: HashSet::new(),
            confirm: None,
            page: Page::List,
            error: None,
            scroll: UniformListScrollHandle::new(),
            _sub,
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        ask(&self.link, Op::Services, window, cx, |this: &mut Self, r, _, cx| {
            match r {
                Ok(Reply::Services(all)) => {
                    this.all = all;
                    // Innerhalb der Gruppen: eigene zuerst, dann was läuft, dann nach Namen
                    this.all.sort_by_key(|s| (!s.own(), !s.running(), s.label().to_lowercase()));
                }
                Err(e) => this.error = Some(e.into()),
                _ => {}
            }
            this.loaded = true;
            this.filter(cx);
        });
    }

    fn filter(&mut self, cx: &mut Context<Self>) {
        let needle = self.search.read(cx).value().to_lowercase();
        self.shown = layout(&self.all, &needle, &self.closed);
        cx.notify();
    }

    /// Schickt eine Aktion und lädt danach neu.
    fn act(&mut self, unit: String, op: Op, window: &mut Window, cx: &mut Context<Self>) {
        self.pending.insert(unit.clone());
        self.error = None;
        ask(&self.link, op, window, cx, move |this: &mut Self, r, window, cx| {
            this.pending.remove(&unit);
            match r {
                Ok(Reply::Text(text)) => this.page = Page::Text { title: unit.into(), text: text.into() },
                Ok(_) => {}
                Err(e) => this.error = Some(format!("{unit}: {e}").into()),
            }
            this.refresh(window, cx);
        });
        cx.notify();
    }

    fn action(&mut self, unit: &str, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.act(unit.into(), Op::ServiceAction { unit: unit.into(), action }, window, cx);
    }

    fn run_confirmed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.confirm.take() {
            Some(Confirm::Stop(u)) => self.action(&u, Action::Stop, window, cx),
            Some(Confirm::Delete(unit)) => self.act(unit.clone(), Op::DeleteService { unit }, window, cx),
            Some(Confirm::Run(path)) => self.act(path.clone(), Op::SudoRun { path }, window, cx),
            None => {}
        }
    }

    /// Neuer Dienst für eine Datei aus dem Reiter „Dateien“
    pub fn add_file(&mut self, dir: &str, file: &str, executable: bool, window: &mut Window, cx: &mut Context<Self>) {
        let user = self.link.agent().map(|a| a.user.clone()).unwrap_or_default();
        let (spec, hint) = spec_for(dir, file, executable, &user);
        self.open_form(Some(spec), false, window, cx);
        if let Page::Form(f) = &mut self.page {
            f.hint = hint.map(Into::into);
        }
    }

    fn open_form(&mut self, spec: Option<Spec>, existing: bool, window: &mut Window, cx: &mut Context<Self>) {
        let user = self.link.agent().map(|a| a.user.clone()).unwrap_or_default();
        let s = spec.unwrap_or(Spec { restart: true, autostart: true, user, ..Default::default() });
        let mut input = |v: &str, hint: &'static str| {
            let v = v.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(hint).default_value(v))
        };
        self.page = Page::Form(Form {
            existing,
            name: input(&s.name, t("z. B. minecraft")),
            description: input(&s.description, t("z. B. Minecraft-Server")),
            command: input(&s.command, t("z. B. java -Xmx4G -jar server.jar nogui")),
            folder: input(&s.folder, t("z. B. /home/steam/minecraft")),
            user: input(&s.user, t("Linux-User")),
            restart: s.restart,
            autostart: s.autostart,
            start_now: !existing,
            busy: false,
            hint: None,
            error: None,
        });
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Page::Form(f) = &mut self.page else { return };
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        let spec = Spec {
            name: text(&f.name),
            description: text(&f.description),
            command: text(&f.command),
            folder: text(&f.folder),
            user: text(&f.user),
            restart: f.restart,
            autostart: f.autostart,
        };
        let taken = !f.existing && self.all.iter().any(|s| s.unit == spec.unit());
        // Ohne die Liste ließe sich nicht erkennen, dass ein vorhandener Dienst ersetzt würde
        let early = (!f.existing && !self.loaded).then(|| t("Die Dienste werden noch gelesen. Bitte gleich noch einmal speichern.").to_string());
        if let Some(e) = spec.check().err().or(early).or(taken.then(|| t("Einen Dienst mit diesem Namen gibt es schon.").into())) {
            f.error = Some(e.into());
            cx.notify();
            return;
        }
        (f.busy, f.error) = (true, None);
        let (unit, start) = (spec.unit(), f.start_now);
        let rx = self.link.spawn(|l| async move {
            l.ask(Op::SaveService { spec }).await?;
            // Neustart übernimmt auch Änderungen an einem laufenden Dienst
            if start { l.ask(Op::ServiceAction { unit, action: Action::Restart }).await } else { Ok(Reply::Done) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let r = rx.await.unwrap_or_else(|_| Err(t("abgebrochen").into()));
            let _ = this.update_in(cx, |this, window, cx| {
                match (r, &mut this.page) {
                    (Err(e), Page::Form(f)) => (f.busy, f.error) = (false, Some(e.into())),
                    (Ok(_), _) => this.page = Page::List,
                    _ => {}
                }
                this.refresh(window, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn group_head(&self, g: Group, count: usize, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (name, hint) = g.text();
        let icon = if self.closed.contains(&g) { L::ChevronRight } else { L::ChevronDown };
        h_flex()
            .id(name)
            .h(px(ROW_H))
            .w_full()
            .px(px(7.))
            .pt(px(10.))
            .gap(px(8.))
            .cursor_pointer()
            .child(Icon::new(icon).size(px(14.)).text_color(p.text_secondary))
            .child(div().text_size(pt(13.)).font_weight(FontWeight::SEMIBOLD).child(format!("{name} ({count})")))
            .child(div().flex_1().min_w_0().truncate().text_size(pt(11.5)).text_color(p.text_tertiary).child(hint))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.closed.remove(&g) {
                    this.closed.insert(g);
                }
                this.filter(cx);
            }))
            .into_any_element()
    }

    fn rows(&mut self, range: std::ops::Range<usize>, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let rights = self.link.rights().clone();
        let mut out = vec![];
        for i in range {
            let s = match self.shown.get(i) {
                Some(Row::Head(g, n)) => {
                    out.push(self.group_head(*g, *n, p, cx));
                    continue;
                }
                Some(Row::Service(i)) => &self.all[*i],
                None => break,
            };
            let (unit, busy, may) = (s.unit.clone(), self.pending.contains(&s.unit), rights.services.allows(&s.unit));
            let (dot, state) = match s.active.as_str() {
                "active" => (p.ok, if s.sub == "running" { t("läuft") } else { t("aktiv") }),
                "activating" | "reloading" => (p.warn, t("startet")),
                "failed" => (p.danger, t("Fehler")),
                "deactivating" => (p.warn, t("stoppt")),
                _ => (p.text.opacity(0.2), t("gestoppt")),
            };
            let click = |action: Action| {
                let unit = unit.clone();
                cx.listener(move |this: &mut Self, _: &ClickEvent, window, cx| this.action(&unit, action, window, cx))
            };
            let mem = if s.mem_bytes > 0 { format::bytes(s.mem_bytes) } else { String::new() };
            let (u1, u2, u3, u4) = (unit.clone(), unit.clone(), unit.clone(), unit.clone());
            let controls = h_flex()
                .flex_shrink_0()
                .w(px(168.))
                .justify_end()
                .when(busy, |d| d.child(div().text_size(pt(12.)).text_color(p.text_tertiary).child("…")))
                .when(!busy && may, |d| {
                    if s.running() {
                        d.child(icon_button(("restart", i), L::RotateCw, p).on_click(click(Action::Restart)))
                            .child(icon_button(("stop", i), L::Square, p).on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm = Some(Confirm::Stop(u1.clone()));
                                cx.notify();
                            })))
                    } else {
                        d.child(icon_button(("start", i), L::Play, p).on_click(click(Action::Start)))
                    }
                })
                .when(!busy && may && rights.autostart && s.own() && self.link.agent().is_some(), |d| {
                    d.child(icon_button(("edit", i), L::Pencil, p).on_click(cx.listener(move |this, _, window, cx| {
                        ask(&this.link, Op::ServiceSpec { unit: u2.clone() }, window, cx, |this: &mut Self, r, window, cx| match r {
                            Ok(Reply::Spec(s)) => this.open_form(Some(s), true, window, cx),
                            Err(e) => this.error = Some(e.into()),
                            _ => {}
                        });
                    })))
                    .child(icon_button(("delete", i), L::Trash, p).on_click(cx.listener(move |this, _, _, cx| {
                        this.confirm = Some(Confirm::Delete(u3.clone()));
                        cx.notify();
                    })))
                })
                .child(icon_button(("log", i), L::ScrollText, p).on_click(cx.listener(move |this, _, window, cx| {
                    let unit = u4.clone();
                    ask(&this.link, Op::Logs { unit: unit.clone() }, window, cx, move |this: &mut Self, r, _, _| match r {
                        Ok(Reply::Text(t)) => this.page = Page::Text { title: tf!("Protokoll von {}", unit).into(), text: t.into() },
                        Err(e) => this.error = Some(e.into()),
                        _ => {}
                    });
                })));
            let toggle = may && rights.autostart && s.can_toggle() && !busy;
            out.push(
                h_flex()
                    .id(("service", i))
                    .h(px(ROW_H))
                    .w_full()
                    .px(px(10.))
                    .gap(px(12.))
                    .rounded(px(10.))
                    .hover({
                        let h = p.hover;
                        move |s| s.bg(h)
                    })
                    .child(div().size(px(9.)).flex_shrink_0().rounded_full().bg(dot))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_size(pt(13.5)).child(SharedString::from(s.label().to_string())))
                            .when(!s.description.is_empty(), |d| {
                                d.child(div().truncate().text_size(pt(11.5)).text_color(p.text_tertiary).child(SharedString::from(s.description.clone())))
                            }),
                    )
                    .when(s.own(), |d| {
                        d.child(div().px(px(8.)).py(px(1.)).rounded_full().bg(p.accent.opacity(0.16)).text_size(pt(11.)).text_color(p.accent).child("RustRack"))
                    })
                    .child(div().w(px(72.)).flex_shrink_0().text_right().text_size(pt(12.)).text_color(p.text_secondary).child(SharedString::from(mem)))
                    .child(div().w(px(66.)).flex_shrink_0().text_size(pt(12.)).text_color(p.text_secondary).child(state))
                    .child(div().w(px(90.)).flex_shrink_0().flex().justify_center().map(|d| {
                        if s.can_toggle() {
                            let next = if s.enabled() { Action::Disable } else { Action::Enable };
                            d.child(
                                switch(("auto", i), s.enabled(), p)
                                    .when(!toggle, |d| d.opacity(0.4).cursor_default())
                                    .when(toggle, |d| d.on_click(click(next))),
                            )
                        } else {
                            d.child(div().text_size(pt(11.5)).text_color(p.text_tertiary).child(SharedString::from(fixed_state(&s.file_state).to_string())))
                        }
                    }))
                    .child(controls)
                    .into_any_element(),
            );
        }
        out
    }

    fn form_view(&self, f: &Form, p: &Palette, cx: &mut Context<Self>) -> Div {
        let admin = self.link.rights().accounts;
        let toggle = |id: &'static str, on: bool, text: &'static str, set: fn(&mut Form)| {
            label_switch(id, on, text, p).on_click(cx.listener(move |this, _, _, cx| {
                if let Page::Form(f) = &mut this.page {
                    set(f);
                }
                cx.notify();
            }))
        };
        v_flex()
            .gap(px(14.))
            .max_w(px(620.))
            .child(title(if f.existing { t("Dienst bearbeiten") } else { t("Neuer Dienst") }))
            .child(field("Name", Input::new(&f.name).disabled(f.existing), p))
            .child(field(t("Beschreibung"), Input::new(&f.description), p))
            .child(field(t("Befehl"), Input::new(&f.command), p))
            .child(field(t("Ordner, in dem er startet"), Input::new(&f.folder), p))
            .child(field(t("Läuft als Linux-User"), Input::new(&f.user).disabled(!admin), p))
            .child(toggle("f-auto", f.autostart, t("Beim Hochfahren des Servers starten"), |f| f.autostart = !f.autostart))
            .child(toggle("f-restart", f.restart, t("Nach einem Absturz neu starten"), |f| f.restart = !f.restart))
            .child(toggle("f-now", f.start_now, if f.existing { t("Jetzt neu starten") } else { t("Jetzt starten") }, |f| f.start_now = !f.start_now))
            .children(f.hint.clone().map(|h| notice(L::TriangleAlert, p.warn, h, p)))
            .children(f.error.clone().map(|e| notice(L::TriangleAlert, p.danger, tr(&e), p)))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        button("f-save", Some(L::Check), if f.busy { t("Wird gespeichert …") } else { t("Speichern") }, Kind::Primary, !f.busy, p)
                            .when(!f.busy, |d| d.on_click(cx.listener(|this, _, window, cx| this.save(window, cx)))),
                    )
                    .child(self.back(t("Abbrechen"), p, cx)),
            )
    }

    fn back(&self, label: &'static str, p: &Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        button("back", None, label, Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
            this.page = Page::List;
            cx.notify();
        }))
    }
}

impl Render for Services {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.english != english() {
            // Der Hinweis steht fest im Feld
            self.english = english();
            self.search.update(cx, |s, cx| s.set_placeholder(t("Dienst suchen"), window, cx));
        }
        let p = Palette::current(cx);
        let frame = v_flex().size_full().px(px(18.)).pt(px(12.)).pb(px(12.)).gap(px(12.));
        match &self.page {
            Page::Form(f) => return frame.child(div().id("form").flex_1().min_h_0().overflow_y_scroll().child(self.form_view(f, &p, cx))),
            Page::Text { title: head, text } => {
                return frame
                    .child(h_flex().child(div().flex_1().min_w_0().child(title(head.clone()))).child(self.back(t("Zurück"), &p, cx)))
                    .child(log_box("text", text.clone(), &p));
            }
            Page::List => {}
        }
        let may_create = self.link.agent().is_some() && self.link.rights().autostart;
        let question = self.confirm.clone().map(|c| {
            let (text, yes) = match &c {
                Confirm::Stop(u) if u.starts_with("ssh") => {
                    (tf!("„{}“ stoppen? Danach kannst du dich nicht mehr mit diesem Server verbinden.", u), t("Stoppen"))
                }
                Confirm::Stop(u) => (tf!("„{}“ stoppen?", u), t("Stoppen")),
                Confirm::Delete(u) => (tf!("„{}“ stoppen und löschen? Die Dateien des Programms bleiben erhalten.", u), t("Löschen")),
                Confirm::Run(f) => (tf!("„{}“ mit Root-Rechten starten?", f), t("Starten")),
            };
            notice(L::TriangleAlert, p.warn, text, &p)
                .items_center()
                .child(button("yes", None, yes, Kind::Danger, true, &p).on_click(cx.listener(|this, _, window, cx| this.run_confirmed(window, cx))))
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
        let scripts = self.scripts.iter().enumerate().map(|(i, path)| {
            let (path, busy) = (path.clone(), self.pending.contains(path));
            button(("script", i), Some(L::Play), path.clone(), Kind::Plain, !busy, &p).when(!busy, |d| {
                d.on_click(cx.listener(move |this, _, _, cx| {
                    this.confirm = Some(Confirm::Run(path.clone()));
                    cx.notify();
                }))
            })
        });
        let head = |t: &'static str, w: f32| div().w(px(w)).flex_shrink_0().child(t);
        let list = if self.shown.is_empty() {
            let text = if self.loaded { t("Kein Dienst gefunden") } else { t("Dienste werden gelesen …") };
            div().p(px(24.)).text_center().text_color(p.text_tertiary).child(text)
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list("services", self.shown.len(), cx.processor(move |this, range, _, cx| this.rows(range, &p, cx)))
                        .track_scroll(&self.scroll)
                        .size_full(),
                )
                .child(Scrollbar::vertical(&self.scroll).id("services-scrollbar"))
        };
        frame
            .child(
                h_flex()
                    .gap(px(10.))
                    .child(div().w(px(270.)).child(Input::new(&self.search).prefix(Icon::new(L::Search).size(px(14.))).cleanable(true)))
                    .child(div().flex_1())
                    .when(may_create, |d| {
                        d.child(
                            button("new", Some(L::Plus), t("Neuer Dienst"), Kind::Primary, true, &p)
                                .on_click(cx.listener(|this, _, window, cx| this.open_form(None, false, window, cx))),
                        )
                    }),
            )
            .when(!self.scripts.is_empty(), |d| {
                d.child(
                    h_flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .child(div().text_size(pt(12.)).text_color(p.text_secondary).child(t("Mit sudo freigegeben")))
                        .children(scripts),
                )
            })
            .children(question)
            .children(error)
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        h_flex()
                            .h(px(28.))
                            .flex_shrink_0()
                            .px(px(10.))
                            .gap(px(12.))
                            .text_size(pt(12.))
                            .text_color(p.text_secondary)
                            .border_b_1()
                            .border_color(p.border)
                            .child(div().flex_1().pl(px(21.)).child("Name"))
                            .child(head("RAM", 72.).text_right())
                            .child(head("Status", 66.))
                            .child(head("Autostart", 90.).text_center())
                            .child(head("", 168.)),
                    )
                    .child(list),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Group, Row, Service, layout, spec_for};
    use std::collections::HashSet;

    #[test]
    fn a_file_becomes_a_startable_service() {
        let s = |dir, file, x| {
            let (s, hint) = spec_for(dir, file, x, "alex");
            assert_eq!((s.check(), s.folder.as_str()), (Ok(()), dir), "{file}");
            (s.name, s.command, hint.is_some())
        };
        let t = |n: &str, c: &str, h| (n.to_string(), c.to_string(), h);
        assert_eq!(s("/srv/minecraft", "server.jar", false), t("minecraft", "java -jar ./server.jar", false));
        assert_eq!(s("/srv/mc", "paper-1.21.jar", false), t("paper-1-21", "java -jar ./paper-1.21.jar", false));
        assert_eq!(s("/srv/ark", "start.sh", true), t("ark", "./start.sh", false));
        assert_eq!(s("/srv/ark", "start.sh", false), t("ark", "bash ./start.sh", false));
        assert_eq!(s("/srv/v", "valheim_server.x86_64", false), t("valheim_server", "./valheim_server.x86_64", true));
        assert_eq!(s("/", "run", true), t("run", "./run", false));
        assert_eq!(s("/srv/a b", "mein $bot.py", false), t("mein--bot", "python3 -u './mein $bot.py'", false));
        assert_eq!(s("/srv/.x", "-rf it's", true).1, r"'./-rf it'\''s'");
    }

    #[test]
    fn services_are_grouped_by_their_switch() {
        let s = |unit: &str, state: &str| Service { unit: unit.into(), file_state: state.into(), ..Default::default() };
        let all = [s("a.service", "static"), s("b.service", "disabled"), s("c.service", "enabled"), s("d.service", "masked"), s("e.service", "enabled-runtime")];
        let (on, off, fixed) = (Row::Head(Group::On, 2), Row::Head(Group::Off, 1), Row::Head(Group::Fixed, 2));
        let row = Row::Service;
        assert_eq!(layout(&all, "", &HashSet::new()), [on, row(2), row(4), off, row(1), fixed, row(0), row(3)]);
        let closed = HashSet::from([Group::On, Group::Fixed]);
        assert_eq!(layout(&all, "", &closed), [on, off, row(1), fixed]);
        assert_eq!(layout(&all, "d.s", &closed), [Row::Head(Group::Fixed, 1), row(3)]);
        assert!(layout(&all, "xyz", &closed).is_empty());
    }
}
