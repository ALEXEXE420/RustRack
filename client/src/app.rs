//! Hauptfenster: links die gespeicherten Server, rechts Anmeldung, Nachfragen oder die Taskansicht des gewählten Servers.

use crate::lang::{t, tr};
use crate::tf;
use crate::connect::{AgentState, Choice, Cmd, Connection, Target, Update};
use crate::glass::{self, Glass};
use crate::dock::{self, Msg, Place, Wish};
use crate::look;
use crate::store::{self, Mode, Server, Store};
use crate::assistants::{self, Assistant};
use crate::mcp;
use crate::menu;
use crate::theme::{Palette, pt};
use crate::update::{self, Release};
use crate::widgets::{Kind, button, card, icon_button, label_switch, notice, switch, title};
use crate::workspace::Workspace;
use futures::StreamExt as _;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::component::{Icon, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

enum Phase {
    Connecting(SharedString),
    UnknownHost(String),
    AgentNeeded(AgentState),
    Ready(Entity<Workspace>),
}

struct Session {
    phase: Phase,
    conn: Rc<Connection>,
    /// Unterscheidet diese Verbindung von einer früheren zum selben Server, deren letzte Meldungen noch eintreffen
    number: u64,
    /// Wird erst nach erfolgreicher Anmeldung gespeichert
    save_secret: Option<String>,
}

struct Form {
    /// Leer = neuer Server
    id: String,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    key: Entity<InputState>,
    mode: Mode,
    error: Option<SharedString>,
}

#[derive(Clone, PartialEq)]
enum UpdateState {
    Idle(Option<SharedString>),
    Checking,
    Available(Release),
    Installing,
    Failed(SharedString),
}

pub struct App {
    settings: bool,
    /// Läuft, solange MCP eingeschaltet ist
    mcp: Option<mcp::Serving>,
    questions: VecDeque<mcp::Question>,
    /// KI-Programme auf diesem PC und die Namen der nicht gefundenen
    assistants: (Vec<Assistant>, Vec<&'static str>),
    /// Was zuletzt mit einem davon geschah: gut oder schlecht
    assistant_note: Option<(bool, SharedString)>,
    update: UpdateState,
    store: Store,
    /// Die Datei war nicht lesbar: dann auch nicht überschreiben
    store_broken: bool,
    selected: Option<String>,
    sessions: HashMap<String, Session>,
    errors: HashMap<String, SharedString>,
    next_number: u64,
    form: Option<Form>,
    confirm_delete: bool,
    secret: Entity<InputState>,
    has_saved_secret: bool,
    keep_secret: bool,
    remember_agentless: bool,
    message: Option<SharedString>,
    pub glass: Glass,
    /// (dunkel, schwarz), wie es zuletzt für die Bausteine galt
    theme: Option<(bool, bool, usize)>,
    /// Zählt Änderungen am Aussehen, damit nur die letzte gespeichert wird
    pub look_changes: u64,
    pub sliders: [FocusHandle; 5],
    /// Von Rusty-Files gestartet: Geht das zu, geht RustRack mit
    guest: bool,
    /// Die Verbindung, auf deren Wunsch das Fenster eingebettet ist
    host: Option<u64>,
    /// Dateien aus Rusty-Files für diesen Server, solange er noch nicht verbunden ist
    pending: Option<(String, Vec<PathBuf>)>,
    _subs: Vec<Subscription>,
}

/// Der gewählte Modus, bei „Wie Windows“ der von Windows
fn is_dark(window: &Window) -> bool {
    match look::get().mode {
        look::Mode::Light => false,
        look::Mode::Dark | look::Mode::Black => true,
        look::Mode::System => matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark),
    }
}

fn apply_component_theme(dark: bool, black: bool, cx: &mut gpui_kit::App) {
    Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
    Theme::update(cx, |t| {
        let (p, host) = (Palette::base(dark, black), look::host());
        t.font_size = pt(16.);
        // Die eigene Fläche liegt über dem Glas; der Hintergrund der Bausteine bleibt frei
        t.background = transparent_black();
        t.popover = p.card_bg;
        t.selection = p.accent.opacity(if dark { 0.45 } else { 0.32 });
        if let Some(font) = host.and_then(|h| h.font.clone()) {
            t.font_family = font.into();
        } else if std::path::Path::new(r"C:\Windows\Fonts\SegUIVar.ttf").exists() {
            t.font_family = "Segoe UI Variable Text".into();
        }
    });
}

impl App {
    pub fn new(guest: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (store, message) = match Store::load() {
            Ok(s) => (s, None),
            Err(e) => (Store::default(), Some(SharedString::from(tf!("{}. Änderungen werden nicht gespeichert.", format!("{e:#}"))))),
        };
        let secret = cx.new(|cx| InputState::new(window, cx).masked(true));
        let subs = vec![
            cx.subscribe_in(&secret, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.connect(window, cx);
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| this.apply_look(window, cx)),
        ];
        // Die Glas-Engine läuft in einem eigenen Thread: bis zum ersten Bild oft nachsehen, danach nur noch auf Ausfälle achten
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(waiting) = this.update_in(cx, |app, window, cx| {
                    if app.glass.poll(window) {
                        cx.notify();
                    }
                    app.glass.waiting()
                }) else {
                    break;
                };
                cx.background_executor().timer(Duration::from_millis(if waiting { 50 } else { 500 })).await;
            }
        })
        .detach();
        // Beim Start und danach alle sechs Stunden nach Updates sehen
        if update::configured() {
            cx.spawn_in(window, async move |this, cx| {
                while this.update_in(cx, |app, window, cx| app.check_update(true, window, cx)).is_ok() {
                    cx.background_executor().timer(Duration::from_secs(6 * 3600)).await;
                }
            })
            .detach();
        }
        let mut app = App {
            settings: false,
            mcp: None,
            assistants: assistants::find(),
            assistant_note: None,
            questions: VecDeque::new(),
            update: UpdateState::Idle(None),
            store_broken: message.is_some(),
            selected: None,
            sessions: HashMap::new(),
            errors: HashMap::new(),
            next_number: 0,
            form: None,
            confirm_delete: false,
            secret,
            has_saved_secret: false,
            keep_secret: true,
            remember_agentless: false,
            message,
            glass: Glass::main(window),
            theme: None,
            look_changes: 0,
            sliders: std::array::from_fn(|_| cx.focus_handle()),
            guest,
            host: None,
            pending: None,
            store,
            _subs: subs,
        };
        app.start_dock(window, cx);
        app.apply_look(window, cx);
        if let Some(first) = app.store.servers.first().map(|s| s.id.clone()) {
            app.select(first, window, cx);
        }
        if app.store.mcp {
            app.start_mcp(window, cx);
        }
        app
    }

    fn start_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Eingebettet hat das Fenster kein eigenes Schließen, auch nicht über Alt+F4: Die Verbindungen wären sonst weg
        window.on_window_should_close(cx, |_, _| !dock::docked());
        dock::go(if self.guest { Place::Hidden } else { Place::Own }, window);
        dock::set_servers(&self.store.servers);
        // Rusty-Files schreibt sein Aussehen bei jeder Änderung neu
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                if cx.background_spawn(async { look::poll() }).await && this.update_in(cx, |app, window, cx| app.apply_look(window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let mut msgs = dock::serve();
        cx.spawn_in(window, async move |this, cx| {
            while let Some((from, m)) = msgs.next().await {
                if this.update_in(cx, |app, window, cx| app.on_dock(from, m, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        if self.guest {
            // Meldet sich niemand, bliebe das Programm sonst unsichtbar liegen
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(30)).await;
                let _ = this.update_in(cx, |app, _, cx| {
                    if app.host.is_none() && dock::docked() {
                        cx.quit();
                    }
                });
            })
            .detach();
        }
    }

    fn on_dock(&mut self, from: u64, m: Msg, window: &mut Window, cx: &mut Context<Self>) {
        match m {
            Msg::Wish(Wish::Dock { look, take }) => {
                if !dock::docked() && !take {
                    return;
                }
                self.host = Some(from);
                look::follow(look);
                dock::go(Place::Docked, window);
                self.apply_look(window, cx);
            }
            Msg::Wish(Wish::Hide) => {
                if dock::docked() && self.host == Some(from) {
                    menu::close(cx);
                    dock::go(Place::Hidden, window);
                }
            }
            Msg::Wish(Wish::Own) => self.undock(window, cx),
            Msg::Wish(Wish::Upload { server, files }) => {
                if self.store.servers.iter().any(|s| s.id == server) && !files.is_empty() {
                    self.pending = Some((server.clone(), files));
                    self.select(server.clone(), window, cx);
                    self.hand_over(window, cx);
                    // Mit gespeicherter Anmeldung geht es ohne weiteren Klick bis zum Ordner
                    let ready = self.has_saved_secret || self.server().is_some_and(|s| !s.key_path.is_empty());
                    if self.pending.is_some() && ready && !self.sessions.contains_key(&server) {
                        self.connect(window, cx);
                    }
                }
            }
            Msg::Gone if self.host == Some(from) => {
                self.host = None;
                if !dock::docked() {
                    return;
                }
                let working = self.sessions.values().any(|s| matches!(&s.phase, Phase::Ready(w) if w.read(cx).working(cx)));
                if self.guest && !working {
                    look::save();
                    cx.quit();
                } else {
                    self.undock(window, cx);
                }
            }
            Msg::Gone => {}
        }
    }

    /// Als eigenes Fenster nach vorn
    fn undock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        menu::close(cx);
        dock::go(Place::Own, window);
        look::follow(None);
        self.apply_look(window, cx);
        window.activate_window();
    }

    /// Gibt wartende Dateien weiter, sobald ihr Server verbunden ist.
    fn hand_over(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, _)) = &self.pending else { return };
        let Some(Session { phase: Phase::Ready(w), .. }) = self.sessions.get(id) else { return };
        let (w, (id, files)) = (w.clone(), self.pending.take().expect("eben geprüft"));
        if !w.update(cx, |w, cx| w.offer(files, window, cx)) {
            let name = self.store.servers.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_default();
            self.message = Some(tf!("Auf „{}“ darfst du keine Dateien hochladen.", name).into());
        }
        cx.notify();
    }

    /// Bringt Farben, Fenster und Glas auf den Stand der Einstellungen.
    pub fn apply_look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (dark, black) = (is_dark(window), look::get().mode == look::Mode::Black);
        // Die Adresse steht für den Inhalt: Jede Änderung von `look.json` ergibt einen neuen
        let theme = Some((dark, black, look::host().map_or(0, |h| std::sync::Arc::as_ptr(&h) as usize)));
        if self.theme != theme {
            self.theme = theme;
            apply_component_theme(dark, black, cx);
        }
        self.glass.sync(dark, window);
        cx.refresh_windows();
        cx.notify();
    }

    fn start_mcp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        *mcp::FREE.lock().unwrap() = self.store.mcp_free.clone();
        let (serving, mut questions) = mcp::serve();
        self.mcp = Some(serving);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(q) = questions.next().await {
                let r = this.update_in(cx, |app, window, cx| {
                    app.questions.push_back(q);
                    // In Rusty-Files gerade nicht zu sehen: Die Frage bliebe sonst unbemerkt
                    if dock::place() == Place::Hidden {
                        app.undock(window, cx);
                    }
                    window.activate_window();
                    cx.notify();
                });
                if r.is_err() {
                    break;
                }
            }
        })
        .detach();
        // Abgelaufene Fragen verschwinden von selbst
        cx.spawn(async move |this, cx| {
            while this
                .update(cx, |app, cx| {
                    let n = app.questions.len();
                    app.questions.retain(|q| !q.answer.is_closed());
                    if n != app.questions.len() {
                        cx.notify();
                    }
                    app.mcp.is_some()
                })
                .unwrap_or(false)
            {
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        })
        .detach();
    }

    /// Der MCP-Server kennt genau die Server, die hier verbunden sind.
    fn publish_links(&self, cx: &gpui_kit::App) {
        let mut all = mcp::SERVERS.lock().unwrap();
        all.clear();
        for s in &self.store.servers {
            if let Some(Session { phase: Phase::Ready(w), .. }) = self.sessions.get(&s.id) {
                let mut name = s.name.clone();
                while all.contains_key(&name) {
                    name.push_str(" (2)");
                }
                all.insert(name, w.read(cx).link.clone());
            }
        }
    }

    fn check_update(&mut self, quiet: bool, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.update, UpdateState::Checking | UpdateState::Installing) {
            return;
        }
        self.update = UpdateState::Checking;
        let job = cx.background_spawn(async { update::check() });
        cx.spawn_in(window, async move |this, cx| {
            let r = job.await;
            let _ = this.update_in(cx, |app, window, cx| {
                app.update = match r {
                    Ok(Some(r)) => UpdateState::Available(r),
                    Ok(None) => UpdateState::Idle(Some(t("RustRack ist aktuell.").into())),
                    Err(_) if quiet => UpdateState::Idle(None),
                    Err(e) => UpdateState::Failed(format!("{e:#}").into()),
                };
                // Ohne Nachfrage nur, wenn gerade nichts verbunden ist: Das Programm startet dabei neu
                if quiet && app.store.auto_update && app.sessions.is_empty() && app.form.is_none() {
                    app.install_update(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn install_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let UpdateState::Available(r) = self.update.clone() else { return };
        self.update = UpdateState::Installing;
        let job = cx.background_spawn(async move { update::install(&r) });
        cx.spawn_in(window, async move |this, cx| {
            let r = job.await;
            let _ = this.update_in(cx, |app, _, cx| match r.and_then(|exe| Ok(std::process::Command::new(exe).arg(update::RESTART).spawn()?)) {
                Ok(_) => cx.quit(),
                Err(e) => {
                    app.update = UpdateState::Failed(format!("{e:#}").into());
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn server(&self) -> Option<&Server> {
        let id = self.selected.as_ref()?;
        self.store.servers.iter().find(|s| s.id == *id)
    }

    fn save(&mut self) {
        dock::set_servers(&self.store.servers);
        if self.store_broken {
            return;
        }
        self.message = self.store.save().err().map(|e| tf!("Die Server-Liste konnte nicht gespeichert werden: {}", format!("{e:#}")).into());
    }

    fn select(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.form = None;
        self.settings = false;
        self.confirm_delete = false;
        self.remember_agentless = false;
        self.has_saved_secret = store::secret(&id).is_some();
        self.selected = Some(id);
        self.secret.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    fn open_form(&mut self, server: Option<Server>, window: &mut Window, cx: &mut Context<Self>) {
        let s = server.unwrap_or(Server { port: 22, ..Default::default() });
        let mut field = |value: String, hint: &'static str| cx.new(|cx| InputState::new(window, cx).placeholder(hint).default_value(value));
        let form = Form {
            name: field(s.name, t("z. B. Spieleserver")),
            host: field(s.host, t("IP-Adresse oder Name")),
            port: field(s.port.to_string(), "22"),
            user: field(s.user, t("z. B. root")),
            key: field(s.key_path, t("leer = Anmeldung mit Passwort")),
            id: s.id,
            mode: s.mode,
            error: None,
        };
        form.name.update(cx, |s, cx| s.focus(window, cx));
        self.form = Some(form);
        self.settings = false;
        self.confirm_delete = false;
        cx.notify();
    }

    fn save_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = &mut self.form else { return };
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        let (name, host, user) = (text(&f.name), text(&f.host), text(&f.user));
        let key_path = text(&f.key).trim_matches('"').to_string();
        let port = text(&f.port).parse::<u16>().ok().filter(|p| *p > 0);
        let problem = if host.is_empty() {
            Some(t("Bitte eine IP-Adresse oder einen Namen eingeben."))
        } else if user.is_empty() {
            Some(t("Bitte einen Benutzernamen eingeben."))
        } else if port.is_none() {
            Some(t("Der Port muss eine Zahl von 1 bis 65535 sein."))
        } else if !key_path.is_empty() && !std::path::Path::new(&key_path).is_file() {
            Some(t("Die Schlüsseldatei gibt es nicht."))
        } else {
            None
        };
        if let Some(e) = problem {
            f.error = Some(e.into());
            cx.notify();
            return;
        }
        let id = if f.id.is_empty() {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            format!("srv-{:x}", now.as_nanos())
        } else {
            f.id.clone()
        };
        let name = if name.is_empty() { host.clone() } else { name };
        let server = Server { id: id.clone(), name, host, port: port.unwrap_or(22), user, key_path, mode: f.mode, agent_version: String::new() };
        match self.store.servers.iter_mut().find(|s| s.id == id) {
            Some(s) => {
                // Ein gespeichertes Passwort gehört zu genau diesem Login und darf nie an einen anderen Server gehen
                if (&s.host, s.port, &s.user, &s.key_path) != (&server.host, server.port, &server.user, &server.key_path) {
                    if let Err(e) = store::set_secret(&id, None) {
                        f.error = Some(tf!("Das alte Passwort ließ sich nicht entfernen: {}", format!("{e:#}")).into());
                        cx.notify();
                        return;
                    }
                    self.sessions.remove(&id);
                }
                *s = server;
            }
            None => self.store.servers.push(server),
        }
        self.errors.remove(&id);
        self.save();
        self.select(id, window, cx);
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.take() else { return };
        self.sessions.remove(&id);
        self.publish_links(cx);
        self.errors.remove(&id);
        self.store.servers.retain(|s| s.id != id);
        self.save();
        if let Err(e) = store::set_secret(&id, None) {
            self.message = Some(tf!("Das gespeicherte Passwort ließ sich nicht entfernen: {}", format!("{e:#}")).into());
        }
        glass::clear_lens(window);
        match self.store.servers.first().map(|s| s.id.clone()) {
            Some(next) => self.select(next, window, cx),
            None => cx.notify(),
        }
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.server().cloned() else { return };
        if self.sessions.contains_key(&s.id) {
            return;
        }
        let typed = self.secret.read(cx).value().to_string();
        let secret = if typed.is_empty() { store::secret(&s.id).unwrap_or_default() } else { typed.clone() };
        if secret.is_empty() && s.key_path.is_empty() {
            self.errors.insert(s.id, t("Bitte das Passwort eingeben.").into());
            cx.notify();
            return;
        }
        let target = Target {
            known_host: self.store.known_hosts.get(&store::host_id(&s.host, s.port)).cloned(),
            host: s.host,
            port: s.port,
            user: s.user,
            key_path: (!s.key_path.is_empty()).then(|| s.key_path.into()),
            secret,
            mode: s.mode,
        };
        self.secret.update(cx, |s, cx| s.set_value("", window, cx));
        self.open(s.id, target, (self.keep_secret && !typed.is_empty()).then_some(typed), window, cx);
    }

    fn open(&mut self, id: String, target: Target, save_secret: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let (conn, mut updates) = Connection::open(target);
        self.next_number += 1;
        let number = self.next_number;
        self.errors.remove(&id);
        let phase = Phase::Connecting(t("Verbindung wird aufgebaut …").into());
        self.sessions.insert(id.clone(), Session { phase, conn: Rc::new(conn), number, save_secret });
        cx.spawn_in(window, async move |this, cx| {
            while let Some(u) = updates.next().await {
                if this.update_in(cx, |app, window, cx| app.on_update(&id, number, u, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// Ohne Agent verbunden, soll aber einen bekommen: neu verbinden und diesmal nachsehen. Fehlt er, kommt die Frage nach der
    /// Installation; ist er längst da, geht es gleich mit ihm weiter.
    fn add_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else { return };
        let Some(Session { phase: Phase::Ready(w), .. }) = self.sessions.get(&id) else { return };
        let mut target = w.read(cx).link.target().clone();
        target.mode = Mode::Ask;
        target.known_host = self.store.known_hosts.get(&store::host_id(&target.host, target.port)).cloned();
        self.remember_agentless = false;
        self.open(id, target, None, window, cx);
        self.publish_links(cx);
    }

    /// Spielt den Agent dieses Clients ein und verbindet neu.
    fn update_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else { return };
        let Some(Session { phase, number, .. }) = self.sessions.get_mut(&id) else { return };
        let Phase::Ready(w) = phase else { return };
        let (link, number) = (w.read(cx).link.clone(), *number);
        *phase = Phase::Connecting(t("Agent wird aktualisiert …").into());
        self.publish_links(cx);
        let mut target = link.target().clone();
        target.known_host = self.server().and_then(|s| self.store.known_hosts.get(&store::host_id(&s.host, s.port)).cloned());
        let rx = link.spawn(|l| async move { l.update_agent().await });
        cx.spawn_in(window, async move |this, cx| {
            let r = rx.await;
            let _ = this.update_in(cx, |app, window, cx| {
                // Der Neustart des Agents beendet die alte Verbindung; hat der Nutzer inzwischen selbst getrennt, bleibt es dabei
                if app.sessions.get(&id).is_none_or(|s| s.number != number) && !app.errors.contains_key(&id) {
                    return;
                }
                match r {
                    Ok(Ok(())) => app.open(id, target, None, window, cx),
                    Ok(Err(e)) => {
                        app.sessions.remove(&id);
                        app.errors.insert(id, tf!("Agent nicht aktualisiert: {}", format!("{e:#}")).into());
                        cx.notify();
                    }
                    Err(_) => {}
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn on_update(&mut self, id: &str, number: u64, u: Update, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.sessions.get_mut(id).filter(|s| s.number == number) else { return };
        match u {
            Update::Step(t) => s.phase = Phase::Connecting(t.into()),
            Update::UnknownHost { fingerprint } => s.phase = Phase::UnknownHost(fingerprint),
            Update::AgentNeeded(a) => {
                s.phase = Phase::AgentNeeded(a);
                self.store_secret(id);
            }
            Update::Ready(link) => {
                let version = link.agent().map(|a| a.version.clone()).unwrap_or_default();
                // Erst jetzt merken: Wer keinen Account hat, käme sonst auch ohne Agent nicht mehr hinein
                let with_agent = link.agent().is_some();
                s.phase = Phase::Ready(cx.new(|cx| Workspace::new(link, window, cx)));
                self.store_secret(id);
                if let Some(s) = self.store.servers.iter_mut().find(|s| s.id == id)
                    && (s.agent_version != version || with_agent && s.mode != Mode::Ask)
                {
                    s.agent_version = version;
                    if with_agent {
                        s.mode = Mode::Ask;
                    }
                    self.save();
                }
                self.hand_over(window, cx);
            }
            // Die Taskansicht zeichnet sich selbst neu
            Update::Snapshot(snap) => {
                if let Phase::Ready(w) = &s.phase {
                    w.update(cx, |w, cx| w.set_snapshot(*snap, cx));
                }
                return;
            }
            Update::Closed(why) => {
                self.sessions.remove(id);
                self.errors.insert(id.to_string(), why.into());
            }
        }
        self.publish_links(cx);
        cx.notify();
    }

    /// Die Anmeldung hat geklappt: Jetzt ist sicher, dass das Passwort stimmt.
    fn store_secret(&mut self, id: &str) {
        let Some(secret) = self.sessions.get_mut(id).and_then(|s| s.save_secret.take()) else { return };
        match store::set_secret(id, Some(&secret)) {
            Ok(()) => self.has_saved_secret |= self.selected.as_deref() == Some(id),
            Err(e) => self.message = Some(tf!("Das Passwort konnte nicht gespeichert werden: {}", format!("{e:#}")).into()),
        }
    }

    fn trust(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        let Some(s) = self.server().cloned() else { return };
        self.store.known_hosts.insert(store::host_id(&s.host, s.port), fingerprint);
        self.save();
        if let Some(session) = self.sessions.get_mut(&s.id) {
            session.conn.send(Cmd::TrustHost(true));
            session.phase = Phase::Connecting(t("Anmeldung läuft …").into());
        }
        cx.notify();
    }

    fn choose(&mut self, choice: Choice, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else { return };
        if choice == Choice::Agentless
            && self.remember_agentless
            && let Some(s) = self.store.servers.iter_mut().find(|s| s.id == id)
        {
            s.mode = Mode::Agentless;
            self.save();
        }
        if let Some(session) = self.sessions.get_mut(&id) {
            session.conn.send(Cmd::Choose(choice));
            let step = if choice == Choice::Install { t("Agent wird installiert …") } else { t("Werte werden gelesen …") };
            session.phase = Phase::Connecting(step.into());
        }
        cx.notify();
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = &self.selected {
            self.sessions.remove(id);
        }
        self.publish_links(cx);
        cx.notify();
    }

    // ------------------------------------------------------------ Zeichnen

    fn sidebar(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let mut rows = Vec::new();
        for (i, s) in self.store.servers.iter().enumerate() {
            let adding = self.settings || self.form.as_ref().is_some_and(|f| f.id.is_empty());
            let selected = !adding && self.selected.as_ref() == Some(&s.id);
            let dot = match self.sessions.get(&s.id).map(|s| &s.phase) {
                Some(Phase::Ready(_)) => p.ok,
                Some(_) => p.warn,
                None if self.errors.contains_key(&s.id) => p.danger,
                None => p.text.opacity(0.2),
            };
            let mut h = DefaultHasher::new();
            s.id.hash(&mut h);
            let (key, id, hover, login) = (
                h.finish(),
                s.id.clone(),
                p.hover,
                if update::newer(update::VERSION, &s.agent_version) { tf!("Agent {} veraltet", s.agent_version) } else { format!("{}@{}", s.user, s.host) },
            );
            rows.push(
                h_flex()
                    .id(("server", i))
                    .relative()
                    .h(px(44.))
                    .w_full()
                    .flex_shrink_0()
                    .px(px(12.))
                    .gap(px(10.))
                    .rounded(px(14.))
                    .cursor_pointer()
                    .when(selected && glass::shown(), |d| d.child(glass::lens_probe(key)))
                    .when(selected && !glass::shown(), |d| d.bg(p.selection))
                    .when(!selected, |d| d.hover(move |s| s.bg(hover)))
                    .child(Icon::new(L::Server).size(px(17.)).text_color(p.accent))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_size(pt(13.5)).child(SharedString::from(s.name.clone())))
                            .child(div().truncate().text_size(pt(11.)).text_color(p.text_tertiary).child(SharedString::from(login))),
                    )
                    .child(div().size(px(8.)).flex_shrink_0().rounded_full().bg(dot))
                    .on_click(cx.listener(move |this, _, window, cx| this.select(id.clone(), window, cx))),
            );
        }
        v_flex()
            .w(px(230.))
            .flex_shrink_0()
            .px(px(8.))
            .pb(px(8.))
            .gap(px(2.))
            .child(
                h_flex()
                    .h(px(34.))
                    .pl(px(12.))
                    .justify_between()
                    .child(div().text_size(pt(12.)).font_weight(FontWeight::SEMIBOLD).text_color(p.text_tertiary).child(t("Server")))
                    .child(div().flex_1())
                    .when(dock::docked(), |d| {
                        d.child(icon_button("undock", L::PictureInPicture2, p).on_click(cx.listener(|this, _, window, cx| this.undock(window, cx))))
                    })
                    .child(icon_button("add", L::Plus, p).on_click(cx.listener(|this, _, window, cx| {
                        glass::clear_lens(window);
                        this.open_form(None, window, cx);
                    }))),
            )
            .child(v_flex().id("servers").flex_1().min_h_0().gap(px(2.)).overflow_y_scroll().children(rows))
            .child({
                let hover = p.hover;
                h_flex()
                    .id("settings")
                    .h(px(38.))
                    .px(px(12.))
                    .gap(px(10.))
                    .rounded(px(14.))
                    .cursor_pointer()
                    .text_size(pt(13.))
                    .text_color(p.text_secondary)
                    .when(self.settings, |d| d.bg(p.selection))
                    .hover(move |s| s.bg(hover))
                    .child(Icon::new(L::Settings).size(px(16.)))
                    .child(div().flex_1().child(t("Einstellungen")))
                    .when(matches!(self.update, UpdateState::Available(_)), |d| d.child(div().size(px(8.)).rounded_full().bg(p.accent)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        glass::clear_lens(window);
                        (this.settings, this.form) = (true, None);
                        (this.assistants, this.assistant_note) = (assistants::find(), None);
                        cx.notify();
                    }))
            })
    }

    /// Eine Zeile je gefundenem KI-Programm: Erst mit dem Eintrag dort findet es RustRack.
    fn assistants_view(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        use assistants::State;
        let small = |t: SharedString| div().text_size(pt(12.5)).text_color(p.text_secondary).child(t);
        let rows = self.assistants.0.iter().enumerate().map(|(i, a)| {
            let (dot, text) = match a.state {
                State::On => (p.ok, t("Verbunden")),
                State::Off => (p.text.opacity(0.25), t("Nicht verbunden")),
                State::Stale => (p.warn, t("Zeigt auf ein anderes RustRack")),
                State::Unreadable => (p.danger, t("Datei nicht lesbar, bitte von Hand eintragen")),
            };
            let act = |id: &'static str, label: &'static str, kind: Kind, on: bool, cx: &mut Context<Self>| {
                button((id, i), None, label, kind, true, p).on_click(cx.listener(move |this, _, _, cx| this.set_assistant(i, on, cx)))
            };
            h_flex()
                .gap(px(10.))
                .child(div().size(px(8.)).flex_shrink_0().rounded_full().bg(dot))
                .child(v_flex().flex_1().min_w_0().child(div().text_size(pt(13.)).child(a.name)).child(small(text.into())))
                .when(a.state == State::On, |d| d.child(act("ai-off", t("Trennen"), Kind::Plain, false, cx)))
                .when(a.state == State::Off, |d| d.child(act("ai-on", t("Verbinden"), Kind::Primary, true, cx)))
                .when(a.state == State::Stale, |d| d.child(act("ai-fix", t("Neu verbinden"), Kind::Primary, true, cx)))
        });
        let snippet = assistants::snippet();
        let copy = snippet.clone();
        v_flex()
            .gap(px(12.))
            .child(small(t("Verbinde hier die KI-Programme, die RustRack benutzen sollen, und starte sie danach neu:").into()))
            .children(rows)
            .children(self.assistant_note.clone().map(|(good, text)| {
                let (icon, color) = if good { (L::Check, p.ok) } else { (L::TriangleAlert, p.danger) };
                notice(icon, color, text, p)
            }))
            .when(!self.assistants.1.is_empty(), |d| d.child(small(tf!("Auf diesem PC nicht gefunden: {}", self.assistants.1.join(", ")).into())))
            .child(small(t("Ein anderes KI-Programm? Dort in den MCP-Einstellungen das hier eintragen. Es muss auf diesem PC laufen: Webseiten wie ChatGPT oder Grok im Browser können RustRack nicht starten.").into()))
            .child(
                h_flex()
                    .items_start()
                    .gap(px(8.))
                    .p(px(10.))
                    .rounded(px(10.))
                    .bg(p.hover)
                    .child(div().flex_1().min_w_0().font_family("Consolas").text_size(pt(12.)).child(SharedString::from(snippet)))
                    .child(icon_button("copy", L::Copy, p).on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone())))),
            )
    }

    /// Schalter je Art der Aktion: an heißt, der Assistent darf sie ohne Nachfrage.
    fn free_view(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        use mcp::Kind::*;
        let small = |t: &'static str| div().text_size(pt(12.5)).text_color(p.text_secondary).child(t);
        let rows = [
            ("free-command", Command, t("Befehle ausführen")),
            ("free-write", Write, t("Dateien schreiben und ersetzen")),
            ("free-delete", Delete, t("Dateien und Ordner löschen")),
            ("free-service", Service, t("Dienste starten, stoppen und Autostart ändern")),
            ("free-process", Process, t("Prozesse beenden")),
        ];
        let free = &self.store.mcp_free;
        v_flex()
            .gap(px(10.))
            .child(div().text_size(pt(13.)).child(t("Ohne Nachfrage erlauben")))
            .child(small(t("Gilt für alle verbundenen Server und alle Assistenten.")))
            .children(rows.map(|(id, kind, text)| {
                label_switch(id, free.contains(&kind), text, p).on_click(cx.listener(move |this, _, _, cx| {
                    let free = &mut this.store.mcp_free;
                    if !free.remove(&kind) {
                        free.insert(kind);
                    }
                    *mcp::FREE.lock().unwrap() = free.clone();
                    this.save();
                    cx.notify();
                }))
            }))
            .when(free.contains(&Command), |d| {
                d.child(notice(L::TriangleAlert, p.warn, t("Mit einem Befehl geht alles, was der angemeldete Account darf, auch Löschen und Dienste stoppen. Die anderen Schalter halten das nicht auf."), p))
            })
    }

    fn set_assistant(&mut self, i: usize, on: bool, cx: &mut Context<Self>) {
        let Some(a) = self.assistants.0.get(i) else { return };
        let note = match a.set(on) {
            Ok(()) if on => (true, tf!("RustRack ist in {} eingetragen. Beende {} jetzt ganz, auch das Symbol neben der Uhr, und starte es neu.", a.name, a.name)),
            Ok(()) => (true, tf!("RustRack ist aus {} entfernt.", a.name)),
            Err(e) => (false, format!("{e:#}")),
        };
        self.assistant_note = Some((note.0, note.1.into()));
        self.assistants = assistants::find();
        cx.notify();
    }

    fn settings_view(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let small = |t: SharedString| div().text_size(pt(13.)).text_color(p.text_secondary).child(t);
        let mcp = card(p)
            .child(title(t("KI-Assistenten (MCP)")))
            .child(small(
                t("Ein KI-Assistent, zum Beispiel Claude, ChatGPT, Grok oder Gemini, kann deine verbundenen Server ansehen und steuern, solange RustRack offen ist. Er hat nur die Rechte des angemeldeten Accounts und sieht keine Passwörter. Ansehen und Lesen geht ohne Nachfrage. Alles, was etwas verändert, musst du erlauben: jedes Mal, oder du gibst es unten frei.")
                    .into(),
            ))
            .child(label_switch("mcp", self.store.mcp, t("Assistenten erlauben"), p).on_click(cx.listener(|this, _, window, cx| {
                this.store.mcp = !this.store.mcp;
                (this.assistants, this.assistant_note) = (assistants::find(), None);
                this.save();
                if this.store.mcp {
                    this.start_mcp(window, cx);
                } else {
                    this.mcp = None;
                    this.questions.clear();
                }
                cx.notify();
            })))
            .when(self.store.mcp, |d| d.child(self.free_view(p, cx)).child(self.assistants_view(p, cx)));
        let state: SharedString = match &self.update {
            _ if update::addon_dir().is_some() => t("Updates für dieses Add-on kommen über Rusty-Files: Einstellungen › Add-ons.").into(),
            _ if !update::configured() => t("Für Updates ist noch kein GitHub-Repo eingetragen.").into(),
            UpdateState::Idle(text) => text.as_ref().map(|s| tr(s).into()).unwrap_or_default(),
            UpdateState::Checking => t("Es wird nach Updates gesucht …").into(),
            UpdateState::Available(r) => tf!("Version {} ist da.", r.version).into(),
            UpdateState::Installing => t("Das Update wird geladen und geprüft. RustRack startet danach neu.").into(),
            UpdateState::Failed(e) => tr(e).into(),
        };
        let updates = card(p)
            .child(title(t("Updates")))
            .child(small(format!("RustRack {}", update::VERSION).into()))
            .when(!state.is_empty(), |d| d.child(small(state)))
            .when(update::configured(), |d| {
                d.child(label_switch("auto", self.store.auto_update, t("Beim Start ohne Nachfrage installieren"), p).on_click(cx.listener(|this, _, _, cx| {
                    this.store.auto_update = !this.store.auto_update;
                    this.save();
                    cx.notify();
                })))
                .child(h_flex().gap(px(8.)).map(|d| match &self.update {
                    UpdateState::Available(_) => d.child(
                        button("install", Some(L::Download), t("Installieren und neu starten"), Kind::Primary, true, p)
                            .on_click(cx.listener(|this, _, window, cx| this.install_update(window, cx))),
                    ),
                    _ => d.child(
                        button("check", Some(L::RefreshCw), t("Jetzt suchen"), Kind::Plain, true, p)
                            .on_click(cx.listener(|this, _, window, cx| this.check_update(false, window, cx))),
                    ),
                }))
            });
        v_flex()
            .gap(px(16.))
            // Als Add-on und eingebettet bestimmt Rusty-Files das Aussehen und die Sprache
            .when(look::host().is_none(), |d| d.child(self.look_view(p, cx)).children(self.glass_view(p, cx)))
            .child(mcp)
            .child(updates)
    }

    /// Rückfrage des Assistenten; liegt über allem, bis sie beantwortet ist.
    fn question_view(&self, p: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        let q = self.questions.front()?;
        let answer = |ok: bool| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, _, cx| {
                if let Some(q) = this.questions.pop_front() {
                    let _ = q.answer.send(ok);
                }
                cx.notify();
            })
        };
        Some(
            v_flex().absolute().inset_0().items_center().justify_center().bg(black().opacity(0.45)).occlude().child(
                v_flex()
                    .w(px(520.))
                    .max_h(relative(0.85))
                    .p(px(20.))
                    .gap(px(14.))
                    .rounded(px(16.))
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .child(h_flex().gap(px(10.)).child(Icon::new(L::Bot).size(px(22.)).text_color(p.accent)).child(title(t("Ein KI-Assistent möchte"))))
                    .child(
                        div()
                            .id("question")
                            .min_h_0()
                            .overflow_y_scroll()
                            .p(px(12.))
                            .rounded(px(10.))
                            .bg(p.hover)
                            .text_size(pt(13.))
                            .child(SharedString::from(q.text.clone())),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(button("allow", Some(L::Check), t("Einmal erlauben"), Kind::Primary, true, p).on_click(answer(true)))
                            .child(button("deny", None, t("Ablehnen"), Kind::Plain, true, p).on_click(answer(false)))
                            .when(self.questions.len() > 1, |d| {
                                let more = tf!("noch {} weitere", self.questions.len() - 1);
                                d.child(div().text_size(pt(12.)).text_color(p.text_tertiary).child(SharedString::from(more)))
                            }),
                    ),
            ),
        )
    }

    fn form_view(&self, f: &Form, p: &Palette, cx: &mut Context<Self>) -> Div {
        let field = |label: &'static str, e: &Entity<InputState>| {
            v_flex().flex_1().min_w_0().gap(px(5.)).child(div().text_size(pt(12.)).text_color(p.text_secondary).child(label)).child(Input::new(e))
        };
        card(p)
            .child(title(if f.id.is_empty() { t("Server hinzufügen") } else { t("Server bearbeiten") }))
            .child(field("Name", &f.name))
            .child(h_flex().gap(px(12.)).child(field(t("IP-Adresse"), &f.host)).child(field("Port", &f.port).flex_none().w(px(90.))))
            .child(field(t("Benutzername"), &f.user))
            .child(h_flex().gap(px(8.)).items_end().child(field(t("SSH-Schlüssel"), &f.key)).child(
                button("browse", Some(L::FolderOpen), t("Durchsuchen …"), Kind::Plain, true, p).on_click(cx.listener(|this, _, window, cx| this.browse_key(window, cx))),
            ))
            .child(
                h_flex()
                    .gap(px(12.))
                    .child(switch("agent", f.mode == Mode::Ask, p).on_click(cx.listener(|this, _, _, cx| {
                        if let Some(f) = &mut this.form {
                            f.mode = if f.mode == Mode::Ask { Mode::Agentless } else { Mode::Ask };
                        }
                        cx.notify();
                    })))
                    .child(div().text_size(pt(13.)).child(if f.mode == Mode::Ask { t("Agent an / installieren") } else { t("Agent aus") })),
            )
            .children(f.error.clone().map(|e| notice(L::TriangleAlert, p.danger, tr(&e), p)))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(button("save", Some(L::Check), t("Speichern"), Kind::Primary, true, p).on_click(cx.listener(|this, _, window, cx| this.save_form(window, cx))))
                    .child(button("cancel", None, t("Abbrechen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
                        this.form = None;
                        cx.notify();
                    }))),
            )
    }

    fn browse_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.form.as_ref().map(|f| f.key.clone()) else { return };
        let picked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: None });
        cx.spawn_in(window, async move |this, cx| match picked.await {
            Ok(Ok(paths)) => {
                if let Some(path) = paths.and_then(|p| p.into_iter().next()) {
                    let text = path.to_string_lossy().into_owned();
                    let _ = key.update_in(cx, |s, window, cx| s.set_value(text, window, cx));
                }
            }
            Ok(Err(e)) => {
                let _ = this.update(cx, |this, cx| {
                    if let Some(f) = &mut this.form {
                        f.error = Some(tf!("Der Auswahldialog ließ sich nicht öffnen: {}", format!("{e:#}")).into());
                    }
                    cx.notify();
                });
            }
            Err(_) => {}
        })
        .detach();
    }

    fn login_view(&self, s: &Server, p: &Palette, cx: &mut Context<Self>) -> Div {
        let server = s.clone();
        let head = h_flex()
            .gap(px(14.))
            .child(
                div()
                    .flex()
                    .size(px(44.))
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .rounded(px(12.))
                    .bg(p.accent.opacity(0.16))
                    .child(Icon::new(L::Server).size(px(22.)).text_color(p.accent)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(title(s.name.clone()))
                    .child(div().truncate().text_size(pt(12.5)).text_color(p.text_secondary).child(SharedString::from(format!("{}@{}:{}", s.user, s.host, s.port)))),
            )
            .child(icon_button("edit", L::Pencil, p).on_click(cx.listener(move |this, _, window, cx| this.open_form(Some(server.clone()), window, cx))))
            .child(icon_button("delete", L::Trash, p).on_click(cx.listener(|this, _, _, cx| {
                this.confirm_delete = true;
                cx.notify();
            })));
        let waiting = self.pending.as_ref().filter(|(id, _)| *id == s.id).map(|(_, files)| {
            notice(L::Upload, p.accent, tf!("Zum Hochladen ausgewählt: {}. Nach dem Anmelden suchst du den Zielordner aus.", crate::files::names(files)), p)
                .items_center()
                .child(button("pending-no", None, t("Abbrechen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
                    this.pending = None;
                    cx.notify();
                })))
        });
        let base = card(p).child(head).children(waiting).children(self.errors.get(&s.id).cloned().map(|e| notice(L::TriangleAlert, p.danger, tr(&e), p)));
        if self.confirm_delete {
            return base.child(notice(L::Trash, p.danger, t("Diesen Server aus der Liste entfernen? Auf dem Server selbst ändert sich nichts."), p)).child(
                h_flex()
                    .gap(px(8.))
                    .child(button("delete-yes", None, t("Entfernen"), Kind::Danger, true, p).on_click(cx.listener(|this, _, window, cx| this.delete(window, cx))))
                    .child(button("delete-no", None, t("Behalten"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_delete = false;
                        cx.notify();
                    }))),
            );
        }
        let label = match (s.key_path.is_empty(), self.has_saved_secret) {
            (true, false) => t("Passwort"),
            (true, true) => t("Passwort (gespeichert, nur zum Ändern eingeben)"),
            (false, false) => t("Passphrase des SSH-Schlüssels (falls er eine hat)"),
            (false, true) => t("Passphrase (gespeichert, nur zum Ändern eingeben)"),
        };
        base.child(
            v_flex()
                .gap(px(5.))
                .child(div().text_size(pt(12.)).text_color(p.text_secondary).child(label))
                .child(Input::new(&self.secret).mask_toggle()),
        )
        .child(
            h_flex()
                .gap(px(12.))
                .child(switch("keep", self.keep_secret, p).on_click(cx.listener(|this, _, _, cx| {
                    this.keep_secret = !this.keep_secret;
                    cx.notify();
                })))
                .child(div().text_size(pt(13.)).child(t("Im Schlüsselbund des Systems speichern"))),
        )
        .child(
            h_flex()
                .child(button("connect", Some(L::Power), t("Verbinden"), Kind::Primary, true, p).on_click(cx.listener(|this, _, window, cx| this.connect(window, cx)))),
        )
    }

    fn cancel_button(&self, p: &Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        button("abort", None, t("Abbrechen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| this.disconnect(cx)))
    }

    fn host_view(&self, s: &Server, fp: &str, p: &Palette, cx: &mut Context<Self>) -> Div {
        let fingerprint = fp.to_string();
        let text = tf!("Mit {}:{} verbindest du dich zum ersten Mal. Stimmt dieser Fingerabdruck mit dem des Servers überein? Erst danach wird das Passwort übertragen.", s.host, s.port);
        card(p)
            .child(title(t("Unbekannter Server")))
            .child(div().text_size(pt(13.)).text_color(p.text_secondary).child(SharedString::from(text)))
            .child(div().p(px(12.)).rounded(px(10.)).bg(p.hover).font_family("Consolas").text_size(pt(12.5)).child(SharedString::from(fp.to_string())))
            .child(
                div()
                    .text_size(pt(12.))
                    .text_color(p.text_tertiary)
                    .child(t("Auf dem Server anzeigen: for f in /etc/ssh/ssh_host_*_key.pub; do ssh-keygen -lf $f; done")),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        button("trust", Some(L::ShieldCheck), t("Vertrauen"), Kind::Primary, true, p)
                            .on_click(cx.listener(move |this, _, _, cx| this.trust(fingerprint.clone(), cx))),
                    )
                    .child(self.cancel_button(p, cx)),
            )
    }

    fn agent_view(&self, state: &AgentState, p: &Palette, cx: &mut Context<Self>) -> Div {
        let (head, text, install) = match state {
            AgentState::Missing => (
                t("Agent nicht installiert"),
                t("Auf diesem Server fehlt der RustRack Agent. Mit Agent stehen alle Funktionen zur Verfügung.").to_string(),
                t("Installieren"),
            ),
            AgentState::Stopped => (t("Agent läuft nicht"), t("Der RustRack Agent ist installiert, aber nicht gestartet.").to_string(), t("Neu einrichten")),
            AgentState::Other(v) => (
                t("Agent passt nicht"),
                tf!("Auf dem Server liegt Version {}. Sie passt nicht zu diesem Client ({}).", v, env!("CARGO_PKG_VERSION")),
                t("Aktualisieren"),
            ),
        };
        let small = |t: SharedString| div().text_size(pt(13.)).text_color(p.text_secondary).child(t);
        card(p)
            .child(title(head))
            .child(small(text.into()))
            .child(small(
                t("Der Client überträgt den Agent über SSH und richtet ihn als systemd-Dienst ein. Dafür braucht der Login root- oder sudo-Rechte. Der Agent öffnet keinen eigenen Port.")
                    .into(),
            ))
            .child(
                h_flex()
                    .gap(px(12.))
                    .child(switch("remember", self.remember_agentless, p).on_click(cx.listener(|this, _, _, cx| {
                        this.remember_agentless = !this.remember_agentless;
                        cx.notify();
                    })))
                    .child(div().text_size(pt(13.)).child(t("„Ohne Agent“ für diesen Server merken"))),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(button("install", Some(L::Download), install, Kind::Primary, true, p).on_click(cx.listener(|this, _, _, cx| this.choose(Choice::Install, cx))))
                    .child(button("without", None, t("Ohne Agent"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| this.choose(Choice::Agentless, cx))))
                    .child(self.cancel_button(p, cx)),
            )
    }

    fn content(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let centered = |c: Div| {
            div()
                .id("page")
                .size_full()
                .overflow_y_scroll()
                .child(v_flex().w_full().items_center().p(px(28.)).child(div().w_full().max_w(px(560.)).child(c)))
                .into_any_element()
        };
        if self.settings {
            return centered(self.settings_view(p, cx));
        }
        if let Some(f) = &self.form {
            return centered(self.form_view(f, p, cx));
        }
        let Some(s) = self.server() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap(px(14.))
                .child(Icon::new(L::Server).size(px(44.)).text_color(p.accent))
                .child(title(t("Noch kein Server")))
                .child(div().text_size(pt(13.)).text_color(p.text_secondary).child(t("Füge deinen ersten Linux-Server hinzu.")))
                .child(
                    button("first", Some(L::Plus), t("Server hinzufügen"), Kind::Primary, true, p)
                        .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
                )
                .into_any_element();
        };
        match self.sessions.get(&s.id).map(|s| &s.phase) {
            None => centered(self.login_view(s, p, cx)),
            Some(Phase::Connecting(step)) => centered(
                card(p)
                    .child(title(s.name.clone()))
                    .child(div().text_size(pt(13.)).text_color(p.text_secondary).child(SharedString::from(tr(step))))
                    .child(h_flex().child(self.cancel_button(p, cx))),
            ),
            Some(Phase::UnknownHost(fp)) => centered(self.host_view(s, fp, p, cx)),
            Some(Phase::AgentNeeded(a)) => centered(self.agent_view(a, p, cx)),
            Some(Phase::Ready(w)) => {
                let agent = w.read(cx).link.agent().cloned();
                let unused = w.read(cx).link.unused_agent();
                let outdated = agent.as_ref().is_some_and(|a| a.rights.accounts && update::newer(update::VERSION, &a.version));
                let info = match &agent {
                    Some(a) => format!("{} · {} ({}) · Agent {}", a.os, a.user, t(a.role.label()), a.version),
                    None => tf!("{}@{} · ohne Agent", s.user, s.host),
                };
                v_flex()
                    .size_full()
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .px(px(18.))
                            .pt(px(14.))
                            .gap(px(10.))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(title(s.name.clone()))
                                    .child(div().truncate().text_size(pt(12.)).text_color(p.text_secondary).child(SharedString::from(info))),
                            )
                            .when(agent.is_none(), |d| {
                                d.child(
                                    button("agent-add", Some(if unused { L::Server } else { L::Download }), if unused { t("Mit Agent verbinden") } else { t("Agent installieren") }, Kind::Primary, true, p)
                                        .on_click(cx.listener(|this, _, window, cx| this.add_agent(window, cx))),
                                )
                            })
                            .when(outdated, |d| {
                                d.child(
                                    button("agent-update", Some(L::Download), t("Agent aktualisieren"), Kind::Primary, true, p)
                                        .on_click(cx.listener(|this, _, window, cx| this.update_agent(window, cx))),
                                )
                            })
                            .child(
                                button("disconnect", Some(L::LogOut), t("Trennen"), Kind::Plain, true, p)
                                    .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
                            ),
                    )
                    .child(div().flex_1().min_h_0().child(w.clone()))
                    .into_any_element()
            }
        }
    }
}

impl Render for App {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let content = self.content(&p, cx);
        let sidebar = self.sidebar(&p, cx);
        let question = self.question_view(&p, cx);
        v_flex()
            .relative()
            .size_full()
            .bg(p.window_bg)
            .text_color(p.text)
            // Sonst schließt sich ein Menü selbst, aber nur, wenn es einmal im Vordergrund war
            .capture_any_mouse_down(|_, _, cx| menu::close(cx))
            .when(!dock::docked(), |d| d.child(
                TitleBar::new().bg(transparent_black()).border_b_0().child(
                    h_flex()
                        .gap(px(8.))
                        .child(Icon::new(L::Server).size(px(15.)).text_color(p.accent))
                        .child(div().text_size(pt(13.)).font_weight(FontWeight::SEMIBOLD).child("RustRack")),
                ),
            ))
            .child(
                h_flex().flex_1().min_h_0().items_stretch().child(sidebar).child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .mr(px(8.))
                        .mb(px(8.))
                        .rounded(px(12.))
                        .overflow_hidden()
                        .bg(p.content_bg)
                        .border_1()
                        .border_color(p.border)
                        .children(self.message.clone().map(|m| div().p(px(12.)).child(notice(L::TriangleAlert, p.warn, tr(&m), &p))))
                        .child(div().flex_1().min_h_0().child(content)),
                ),
            )
            .children(question)
    }
}
