//! Reiter „Dateien“.

use crate::lang::{t, tr};
use crate::tf;
use crate::editor;
use crate::format;
use crate::link::Link;
use crate::menu::{self, Item};
use crate::remote::{self, Disk};
use crate::sftp::{self, Entry, Progress, join, parent};
use rustrack_shared::protocol::FileAction;
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, button, icon_button, notice};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const ROW_H: f32 = 34.;

enum Prompt {
    NewFolder(Entity<InputState>),
    Rename(String, Entity<InputState>),
    Delete(Vec<String>),
    /// Hochladen würde diese Namen ersetzen
    Overwrite(Vec<PathBuf>, Vec<String>),
    OverwriteLocal(PathBuf, Vec<(String, Entry)>, Vec<String>),
}

struct Transfer {
    up: bool,
    progress: Arc<Progress>,
    started: Instant,
}

/// Kopiert oder ausgeschnitten, wartet aufs Einfügen
struct Clip {
    cut: bool,
    paths: Vec<String>,
}

/// Fenster „Verschieben nach …“
struct MoveTo {
    paths: Vec<String>,
    input: Entity<InputState>,
    error: Option<SharedString>,
    busy: bool,
}

/// Was beim Ziehen innerhalb der Liste mitkommt
#[derive(Clone)]
struct Dragged {
    paths: Vec<String>,
}

struct DragLabel(SharedString, Palette);

impl Render for DragLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let p = &self.1;
        h_flex()
            .px(px(12.))
            .py(px(6.))
            .gap(px(8.))
            .rounded_full()
            .bg(p.accent)
            .text_color(p.accent_text)
            .text_size(pt(12.5))
            .shadow_lg()
            .child(Icon::new(L::Files).size(px(14.)))
            .child(self.0.clone())
    }
}

/// Diese Datei soll ein Dienst werden.
pub struct ToAutostart {
    pub dir: String,
    pub file: String,
    pub executable: bool,
}

/// In diesem Ordner eine Konsole öffnen.
pub struct OpenTerminal(pub String);

impl EventEmitter<ToAutostart> for Files {}
impl EventEmitter<OpenTerminal> for Files {}

pub struct Files {
    link: Link,
    path: String,
    address: Entity<InputState>,
    entries: Vec<Entry>,
    selected: BTreeSet<usize>,
    anchor: usize,
    hidden: bool,
    loading: bool,
    /// Verwirft Antworten auf überholte Anfragen
    request: u64,
    prompt: Option<Prompt>,
    transfer: Option<Transfer>,
    /// Aus Rusty-Files geschickt; der Nutzer sucht noch den Ordner aus
    offer: Vec<PathBuf>,
    /// Läuft gerade etwas auf dem Server (Kopieren, Entpacken …), steht hier, was
    busy: Option<SharedString>,
    error: Option<SharedString>,
    clip: Option<Clip>,
    move_to: Option<MoveTo>,
    disks: Vec<Disk>,
    disks_open: bool,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    _subs: Vec<Subscription>,
}

fn valid_name(e: &Entity<InputState>, cx: &App) -> Option<String> {
    let n = e.read(cx).value().trim().to_string();
    (!n.is_empty() && n != "." && n != ".." && !n.contains('/')).then_some(n)
}

/// Wie die ausgesuchten Dateien in einem Satz heißen
pub fn names(files: &[PathBuf]) -> String {
    match files {
        [one] => tf!("„{}“", one.file_name().unwrap_or_default().to_string_lossy()),
        all => tf!("{} Einträge", all.len()),
    }
}

impl Files {
    pub fn new(link: Link, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let address = cx.new(|cx| InputState::new(window, cx));
        let subs = vec![cx.subscribe_in(&address, window, |this, e, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                let path = e.read(cx).value().trim().to_string();
                this.open(path, window, cx);
            }
        })];
        let mut this = Files {
            link,
            path: "/".into(),
            address,
            entries: vec![],
            selected: BTreeSet::new(),
            anchor: 0,
            hidden: false,
            loading: false,
            request: 0,
            prompt: None,
            transfer: None,
            offer: vec![],
            busy: None,
            error: None,
            clip: None,
            move_to: None,
            disks: vec![],
            disks_open: false,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            _subs: subs,
        };
        this.open(".".into(), window, cx);
        this.load_disks(window, cx);
        this
    }

    /// Diese Dateien von diesem PC sollen her. Wohin, bestätigt der Nutzer im passenden Ordner.
    pub fn offer(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.offer = files;
        cx.notify();
    }

    /// Überträgt oder ändert hier gerade etwas?
    pub fn working(&self) -> bool {
        self.transfer.is_some() || self.busy.is_some()
    }

    fn offer_view(&self, p: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        if self.offer.is_empty() {
            return None;
        }
        let what = names(&self.offer);
        // Vor der ersten Antwort des Servers steht der Ordner noch nicht fest
        let free = !self.working() && !self.loading;
        Some(
            notice(L::Upload, p.accent, tf!("{} hochladen: Öffne den Zielordner und klicke auf „Hierher hochladen“.", what), p)
                .items_center()
                .child(button("offer-yes", Some(L::Upload), t("Hierher hochladen"), Kind::Primary, free, p).when(free, |d| {
                    d.on_click(cx.listener(|this, _, window, cx| this.upload(this.offer.clone(), false, window, cx)))
                }))
                .child(button("offer-no", None, t("Abbrechen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
                    this.offer.clear();
                    cx.notify();
                }))),
        )
    }

    fn open(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        self.request += 1;
        let (request, same) = (self.request, path == self.path);
        self.loading = true;
        let rx = self.link.spawn(|l| async move { sftp::list(&*l.sftp().await?, &path).await });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(r) = rx.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.request != request {
                    return;
                }
                this.loading = false;
                match r {
                    Ok((path, entries)) => {
                        let keep: Vec<String> = if same { this.names() } else { vec![] };
                        this.path = path.clone();
                        this.entries = entries.into_iter().filter(|e| this.hidden || !e.name.starts_with('.')).collect();
                        this.selected = (0..this.entries.len()).filter(|i| keep.contains(&this.entries[*i].name)).collect();
                        this.address.update(cx, |s, cx| s.set_value(path, window, cx));
                        if !same {
                            this.prompt = None;
                            this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                        }
                    }
                    Err(e) => this.error = Some(format!("{e:#}").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open(self.path.clone(), window, cx);
    }

    fn load_disks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = self.link.spawn(|l| async move { remote::disks(&l).await });
        cx.spawn_in(window, async move |this, cx| {
            // Ohne Antwort bleibt die Anzeige einfach weg
            if let Ok(Ok(disks)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.disks = disks;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn names(&self) -> Vec<String> {
        self.selected.iter().filter_map(|i| self.entries.get(*i)).map(|e| e.name.clone()).collect()
    }

    fn selected_paths(&self) -> Vec<String> {
        self.names().iter().map(|n| join(&self.path, n)).collect()
    }

    /// Führt etwas auf dem Server aus und lädt den Ordner danach neu. `busy` zeigt solange an, was passiert.
    /// `back` kommt bei einem Fehler zurück, damit man seine Eingabe verbessern kann, statt neu anzufangen.
    fn job<F: Future<Output = anyhow::Result<()>> + Send + 'static>(
        &mut self,
        busy: Option<String>,
        back: Option<Prompt>,
        f: impl FnOnce(Link) -> F,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt = None;
        self.error = None;
        self.busy = busy.map(Into::into);
        let rx = self.link.spawn(f);
        cx.spawn_in(window, async move |this, cx| {
            let r = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.transfer = None;
                this.busy = None;
                match r {
                    Ok(Err(e)) => {
                        this.error = Some(format!("{e:#}").into());
                        if this.prompt.is_none() {
                            this.prompt = back;
                        }
                    }
                    Err(_) => this.error = Some(t("Die Verbindung zum Server ist beendet.").into()),
                    Ok(Ok(())) => {}
                }
                this.reload(window, cx);
                this.load_disks(window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn begin(&mut self, up: bool, cx: &mut Context<Self>) -> Arc<Progress> {
        let progress = Arc::new(Progress::default());
        self.transfer = Some(Transfer { up, progress: progress.clone(), started: Instant::now() });
        cx.spawn(async move |this, cx| {
            while this.update(cx, |t, cx| { cx.notify(); t.transfer.is_some() }).unwrap_or(false) {
                cx.background_executor().timer(Duration::from_millis(150)).await;
            }
        })
        .detach();
        progress
    }

    fn upload(&mut self, files: Vec<PathBuf>, sure: bool, window: &mut Window, cx: &mut Context<Self>) {
        if files.is_empty() || self.transfer.is_some() {
            return;
        }
        let to = self.path.clone();
        if sure {
            if files == self.offer {
                self.offer.clear();
            }
            let p = self.begin(true, cx);
            self.job(None, None, |l| async move {
                let paths: Vec<String> = files.iter().filter_map(|f| Some(join(&to, f.file_name()?.to_str()?))).collect();
                l.logged(FileAction::Upload, &paths, None, async { sftp::upload(&l.transfer().await?, &files, &to, &p).await }).await
            }, window, cx);
            return;
        }
        // Auf dem Server nachsehen, nicht in der Anzeige: Die kann veraltet sein oder Verstecktes auslassen
        let rx = self.link.spawn({
            let files = files.clone();
            |l| async move {
                let s = l.sftp().await?;
                let mut twice = vec![];
                for n in files.iter().filter_map(|f| f.file_name()?.to_str()) {
                    if s.try_exists(join(&to, n)).await? {
                        twice.push(n.to_string());
                    }
                }
                anyhow::Ok(twice)
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(r) = rx.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                match r {
                    Ok(t) if t.is_empty() => this.upload(files, true, window, cx),
                    Ok(t) => this.prompt = Some(Prompt::Overwrite(files, t)),
                    Err(e) => this.error = Some(format!("{e:#}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Auswahl aus dem Windows-Dialog; geht er nicht auf, steht der Grund im Fenster.
    fn picked(&mut self, r: Result<anyhow::Result<Option<Vec<PathBuf>>>, futures::channel::oneshot::Canceled>, cx: &mut Context<Self>) -> Option<Vec<PathBuf>> {
        match r {
            Ok(Ok(paths)) => return paths,
            Ok(Err(e)) => self.error = Some(tf!("Der Auswahldialog ließ sich nicht öffnen: {}", format!("{e:#}")).into()),
            Err(_) => self.error = Some(t("Der Auswahldialog wurde unterbrochen.").into()),
        }
        cx.notify();
        None
    }

    fn pick_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: None });
        cx.spawn_in(window, async move |this, cx| {
            let picked = picked.await;
            let _ = this.update_in(cx, |t, window, cx| {
                if let Some(paths) = t.picked(picked, cx) {
                    t.upload(paths, false, window, cx);
                }
            });
        })
        .detach();
    }

    fn pick_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let files: Vec<(String, Entry)> = self.selected.iter().filter_map(|i| self.entries.get(*i)).map(|e| (join(&self.path, &e.name), e.clone())).collect();
        if files.is_empty() || self.transfer.is_some() {
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: None });
        cx.spawn_in(window, async move |this, cx| {
            let picked = picked.await;
            let Ok(paths) = this.update(cx, |t, cx| t.picked(picked, cx)) else { return };
            if let Some(to) = paths.and_then(|p| p.into_iter().next()) {
                let twice: Vec<String> = files.iter().map(|(_, e)| sftp::local_name(&e.name)).filter(|n| to.join(n).exists()).collect();
                let _ = this.update_in(cx, |t, window, cx| {
                    if twice.is_empty() {
                        t.download(files, to, window, cx);
                    } else {
                        t.prompt = Some(Prompt::OverwriteLocal(to, files, twice));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn download(&mut self, files: Vec<(String, Entry)>, to: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let p = self.begin(false, cx);
        self.job(None, None, |l| async move {
            let paths: Vec<String> = files.iter().map(|f| f.0.clone()).collect();
            l.logged(FileAction::Download, &paths, None, async { sftp::download(&l.transfer().await?, &files, &to, &p).await }).await
        }, window, cx);
    }

    fn ask_name(&mut self, rename: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let value = rename.clone().unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Name").default_value(value));
        input.update(cx, |s, cx| s.focus(window, cx));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.answer(window, cx);
            }
        });
        self._subs.truncate(1);
        self._subs.push(sub);
        self.prompt = Some(match rename {
            Some(old) => Prompt::Rename(old, input),
            None => Prompt::NewFolder(input),
        });
        cx.notify();
    }

    fn answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dir = self.path.clone();
        let Some(prompt) = self.prompt.take() else { return };
        match prompt {
            Prompt::NewFolder(ref e) => match valid_name(e, cx) {
                Some(n) => self.job(None, Some(prompt), |l| async move {
                    let path = [join(&dir, &n)];
                    l.logged(FileAction::NewFolder, &path, None, async { Ok(l.sftp().await?.create_dir(path[0].as_str()).await?) }).await
                }, window, cx),
                None => (self.error, self.prompt) = (Some(t("Dieser Name geht nicht.").into()), Some(prompt)),
            },
            Prompt::Rename(ref old, ref e) => match valid_name(e, cx) {
                Some(n) if n == *old => self.error = None,
                Some(n) => {
                    let old = old.clone();
                    // Der Server lehnt ab, wenn es das Ziel schon gibt
                    self.job(None, Some(prompt), |l| async move {
                        let (from, to) = ([join(&dir, &old)], join(&dir, &n));
                        l.logged(FileAction::Rename, &from, Some(&to), async { Ok(l.sftp().await?.rename(from[0].as_str(), to.as_str()).await?) }).await
                    }, window, cx)
                }
                None => (self.error, self.prompt) = (Some(t("Dieser Name geht nicht.").into()), Some(prompt)),
            },
            Prompt::Delete(names) => {
                let busy = (names.len() > 1).then(|| tf!("{} Einträge werden gelöscht …", names.len()));
                self.job(
                    busy,
                    None,
                    |l| async move {
                        let paths: Vec<String> = names.iter().map(|n| join(&dir, n)).collect();
                        l.logged(FileAction::Delete, &paths, None, async {
                            let s = l.sftp().await?;
                            for p in &paths {
                                sftp::delete(&s, p).await?;
                            }
                            Ok(())
                        })
                        .await
                    },
                    window,
                    cx,
                )
            }
            Prompt::Overwrite(files, _) => self.upload(files, true, window, cx),
            Prompt::OverwriteLocal(to, files, _) => self.download(files, to, window, cx),
        }
        cx.notify();
    }

    // ------------------------------------------------------------ Ausschneiden, Kopieren, Einfügen, Verschieben

    fn set_clip(&mut self, cut: bool, cx: &mut Context<Self>) {
        let paths = self.selected_paths();
        if !paths.is_empty() {
            self.clip = Some(Clip { cut, paths });
        }
        cx.notify();
    }

    /// Fügt ein, was kopiert oder ausgeschnitten wurde: in `into` oder den offenen Ordner.
    fn paste(&mut self, into: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.clip.take() else { return };
        let to = into.unwrap_or_else(|| self.path.clone());
        let n = clip.paths.len();
        let what = if n == 1 { t("1 Eintrag").into() } else { tf!("{} Einträge", n) };
        if clip.cut {
            self.job(Some(tf!("{} wird verschoben …", what)), None, |l| async move { l.logged(FileAction::Move, &clip.paths, Some(&to), remote::move_to(&l, &clip.paths, &to)).await }, window, cx);
        } else {
            // Kopiertes lässt sich mehrmals einfügen
            let paths = clip.paths.clone();
            self.clip = Some(clip);
            self.job(Some(tf!("{} wird kopiert …", what)), None, |l| async move { l.logged(FileAction::Copy, &paths, Some(&to), remote::copy(&l, &paths, &to)).await }, window, cx);
        }
    }

    fn move_into(&mut self, paths: Vec<String>, to: String, window: &mut Window, cx: &mut Context<Self>) {
        // Auf sich selbst fallen lassen: einfach nichts tun
        if paths.is_empty() || paths.contains(&to) || paths.iter().all(|p| parent(p) == to) {
            return;
        }
        let n = paths.len();
        let busy = if n == 1 { t("Wird verschoben …").into() } else { tf!("{} Einträge werden verschoben …", n) };
        self.job(Some(busy), None, |l| async move { l.logged(FileAction::Move, &paths, Some(&to), remote::move_to(&l, &paths, &to)).await }, window, cx);
    }

    fn ask_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t("/pfad/zum/ordner")).default_value(self.path.clone()));
        input.update(cx, |s, cx| s.focus(window, cx));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.do_move(window, cx);
            }
        });
        self._subs.truncate(1);
        self._subs.push(sub);
        self.move_to = Some(MoveTo { paths, input, error: None, busy: false });
        cx.notify();
    }

    fn do_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(m) = &mut self.move_to else { return };
        if m.busy {
            return;
        }
        let typed = m.input.read(cx).value().trim().to_string();
        if typed.is_empty() {
            m.error = Some(t("Bitte einen Ordner eingeben.").into());
            cx.notify();
            return;
        }
        // Ohne „/“ am Anfang gilt der Pfad ab dem offenen Ordner
        let to = if typed.starts_with('/') || typed.starts_with('~') { typed } else { join(&self.path, &typed) };
        let paths = m.paths.clone();
        (m.busy, m.error) = (true, None);
        let rx = self.link.spawn(|l| async move {
            let s = l.sftp().await?;
            let to = if let Some(rest) = to.strip_prefix('~') { format!("{}{rest}", s.canonicalize(".").await?) } else { to };
            let missing = || anyhow::anyhow!("Den Ordner „{to}“ gibt es nicht.");
            let real = s.canonicalize(to.as_str()).await.map_err(|_| missing())?;
            if !s.metadata(real.as_str()).await.map_err(|_| missing())?.file_type().is_dir() {
                anyhow::bail!("„{real}“ ist kein Ordner.");
            }
            l.logged(FileAction::Move, &paths, Some(&real), remote::move_to(&l, &paths, &real)).await
        });
        cx.spawn_in(window, async move |this, cx| {
            let r = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match r {
                    Ok(Ok(())) => this.move_to = None,
                    Ok(Err(e)) => {
                        if let Some(m) = &mut this.move_to {
                            (m.busy, m.error) = (false, Some(format!("{e:#}").into()));
                        }
                    }
                    Err(_) => this.move_to = None,
                }
                this.reload(window, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // ------------------------------------------------------------ Öffnen, Bearbeiten, Entpacken

    fn edit(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let path = join(&self.path, &name);
        self.busy = Some(tf!("„{}“ wird geöffnet …", name).into());
        let rx = self.link.spawn(|l| async move { l.logged(FileAction::Open, std::slice::from_ref(&path), None, remote::load_text(&l, &path)).await });
        cx.spawn_in(window, async move |this, cx| {
            let r = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                match r {
                    Ok(Ok(text)) => {
                        if let Err(e) = editor::open(this.link.clone(), text, cx) {
                            this.error = Some(tf!("Der Texteditor ließ sich nicht öffnen: {}", format!("{e:#}")).into());
                        }
                    }
                    Ok(Err(e)) => this.error = Some(format!("{e:#}").into()),
                    Err(_) => this.error = Some(t("Die Verbindung zum Server ist beendet.").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn extract(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let path = join(&self.path, &name);
        self.job(Some(tf!("„{}“ wird entpackt …", name)), None, |l| async move { l.logged(FileAction::Extract, std::slice::from_ref(&path), None, remote::extract(&l, &path)).await.map(|_| ()) }, window, cx);
    }

    fn activate(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = self.entries.get(i).cloned() else { return };
        if e.dir {
            self.open(join(&self.path, &e.name), window, cx);
        } else if e.size <= remote::MAX_TEXT && remote::archive_kind(&e.name).is_none() {
            self.edit(e.name, window, cx);
        }
    }

    // ------------------------------------------------------------ Maus und Tastatur

    fn click(&mut self, i: usize, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if self.entries.get(i).is_none() {
            return;
        }
        if ev.click_count() == 2 {
            self.activate(i, window, cx);
            return;
        }
        let m = ev.modifiers();
        if m.control {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
            self.anchor = i;
        } else if m.shift {
            self.selected = (self.anchor.min(i)..=self.anchor.max(i)).collect();
        } else {
            self.selected = [i].into();
            self.anchor = i;
        }
        cx.notify();
    }

    fn right_click(&mut self, row: Option<usize>, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if let Some(i) = row
            && !self.selected.contains(&i)
        {
            self.selected = [i].into();
            self.anchor = i;
        }
        if row.is_none() {
            self.selected.clear();
        }
        cx.notify();
        self.open_menu(row, at, window, cx);
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let ctrl = k.modifiers.control && !k.modifiers.alt;
        let one = (self.selected.len() == 1).then(|| self.selected.first().copied()).flatten();
        match k.key.as_str() {
            "c" if ctrl => self.set_clip(false, cx),
            "x" if ctrl => self.set_clip(true, cx),
            "v" if ctrl => self.paste(None, window, cx),
            "a" if ctrl => {
                self.selected = (0..self.entries.len()).collect();
                cx.notify();
            }
            "delete" if !self.selected.is_empty() => {
                self.prompt = Some(Prompt::Delete(self.names()));
                cx.notify();
            }
            "f2" if one.is_some() => {
                let name = self.names().pop();
                self.ask_name(name, window, cx);
            }
            "enter" => {
                if let Some(i) = one {
                    self.activate(i, window, cx);
                }
            }
            "backspace" => self.open(parent(&self.path), window, cx),
            "escape" => {
                self.selected.clear();
                cx.notify();
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn rows(&mut self, range: std::ops::Range<usize>, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let cut: Vec<&String> = self.clip.iter().filter(|c| c.cut).flat_map(|c| &c.paths).collect();
        let selected_paths = self.selected_paths();
        range
            .filter_map(|i| {
                let e = self.entries.get(i)?;
                let path = join(&self.path, &e.name);
                let (selected, hover, accent) = (self.selected.contains(&i), p.hover, p.accent);
                let icon = if e.dir { L::Folder } else if remote::archive_kind(&e.name).is_some() { L::FileArchive } else { L::File };
                let is_cut = cut.contains(&&path);
                // Versteckte Einträge blasser; Ausgeschnittenes ist es schon als ganze Zeile
                let dim = if e.name.starts_with('.') && !is_cut { 0.5 } else { 1. };
                let cell = |t: String, w: f32| div().w(px(w)).flex_shrink_0().text_size(pt(12.)).text_color(p.text_secondary.opacity(dim)).child(SharedString::from(t));
                // Gezogen wird die ganze Auswahl, wenn die Zeile dazugehört, sonst nur sie
                let dragged = if selected { selected_paths.clone() } else { vec![path.clone()] };
                let label: SharedString = match dragged.as_slice() {
                    [one] => one.rsplit('/').next().unwrap_or_default().to_string().into(),
                    all => tf!("{} Einträge", all.len()).into(),
                };
                let palette = *p;
                Some(
                    h_flex()
                        .id(("file", i))
                        .h(px(ROW_H))
                        .w_full()
                        .px(px(10.))
                        .gap(px(10.))
                        .rounded(px(8.))
                        .when(is_cut, |d| d.opacity(0.45))
                        .when(selected, |d| d.bg(p.selection))
                        .when(!selected, |d| d.hover(move |s| s.bg(hover)))
                        .child(Icon::new(icon).size(px(16.)).text_color(if e.dir { p.accent } else { p.text_tertiary }.opacity(dim)))
                        .child(div().flex_1().min_w_0().truncate().text_size(pt(13.)).text_color(p.text.opacity(dim)).child(SharedString::from(e.name.clone())))
                        .when(e.link, |d| d.child(Icon::new(L::Link).size(px(12.)).text_color(p.text_tertiary.opacity(dim))))
                        .child(cell(if e.dir { String::new() } else { format::bytes(e.size) }, 90.).text_right())
                        .child(cell(format::time(e.mtime), 130.))
                        .child(cell(format::mode(e.mode), 80.).font_family("Consolas"))
                        .on_click(cx.listener(move |this, ev, window, cx| {
                            cx.stop_propagation();
                            this.click(i, ev, window, cx);
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                this.right_click(Some(i), ev.position, window, cx);
                            }),
                        )
                        .on_drag(Dragged { paths: dragged }, move |_, _, _, cx| cx.new(|_| DragLabel(label.clone(), palette)))
                        .when(e.dir, |d| {
                            d.drag_over::<Dragged>(move |s, _, _, _| s.bg(accent.opacity(0.22)))
                                .on_drop(cx.listener(move |this, d: &Dragged, window, cx| this.move_into(d.paths.clone(), path.clone(), window, cx)))
                        })
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn prompt_view(&self, prompt: &Prompt, p: &Palette, cx: &mut Context<Self>) -> Div {
        let some = |v: &[String]| match v {
            [one] => tf!("„{}“", one),
            all => tf!("{} Einträge", all.len()),
        };
        let (text, input, yes, kind) = match prompt {
            Prompt::NewFolder(e) => (t("Neuer Ordner").into(), Some(e), t("Anlegen"), Kind::Primary),
            Prompt::Rename(old, e) => (tf!("„{}“ umbenennen", old), Some(e), t("Umbenennen"), Kind::Primary),
            Prompt::Delete(v) => (tf!("{} endgültig löschen? Auf dem Server gibt es keinen Papierkorb.", some(v)), None, t("Löschen"), Kind::Danger),
            Prompt::Overwrite(_, v) => (tf!("Auf dem Server gibt es schon {}. Überschreiben?", some(v)), None, t("Überschreiben"), Kind::Danger),
            Prompt::OverwriteLocal(_, _, v) => (tf!("Im Zielordner gibt es schon {}. Überschreiben?", some(v)), None, t("Überschreiben"), Kind::Danger),
        };
        let color = if kind == Kind::Danger { p.warn } else { p.accent };
        notice(if kind == Kind::Danger { L::TriangleAlert } else { L::Pencil }, color, text, p)
            .items_center()
            .children(input.map(|e| div().w(px(260.)).child(Input::new(e))))
            .child(button("yes", None, yes, kind, true, p).on_click(cx.listener(|this, _, window, cx| this.answer(window, cx))))
            .child(button("no", None, t("Abbrechen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
                this.prompt = None;
                this.error = None;
                cx.notify();
            })))
    }

    fn transfer_view(&self, job: &Transfer, p: &Palette, cx: &mut Context<Self>) -> Div {
        let (done, total) = (job.progress.done.load(Ordering::Relaxed), job.progress.total.load(Ordering::Relaxed));
        let file = job.progress.file.lock().unwrap().clone();
        let resumed = job.progress.resumed.load(Ordering::Relaxed);
        let mut state = tf!("{} von {}", format::bytes(done), format::bytes(total));
        let secs = job.started.elapsed().as_secs_f64();
        if secs > 3. && done > resumed {
            let rate = (done - resumed) as f64 / secs;
            let left = (total.saturating_sub(done) as f64 / rate) as u64;
            let left = if left < 60 { t("unter 1 Min").into() } else { format::uptime(left) };
            state += &tf!(" · {} · noch {}", format::rate(rate), left);
        }
        if resumed > 0 {
            state += t(" · fortgesetzt");
        }
        let share = if total == 0 { 0. } else { (done as f32 / total as f32).min(1.) };
        h_flex()
            .gap(px(12.))
            .p(px(12.))
            .rounded(px(12.))
            .bg(p.tile_bg)
            .child(Icon::new(if job.up { L::Upload } else { L::Download }).size(px(16.)).text_color(p.accent))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(6.))
                    .child(h_flex().gap(px(10.)).text_size(pt(12.5)).child(div().flex_1().min_w_0().truncate().child(SharedString::from(file))).child(
                        div().flex_shrink_0().text_color(p.text_secondary).child(SharedString::from(state)),
                    ))
                    .child(div().h(px(4.)).w_full().rounded_full().bg(p.text.opacity(0.1)).child(div().h_full().rounded_full().bg(p.accent).w(relative(share)))),
            )
            .child(button("cancel", None, t("Abbrechen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, _| {
                if let Some(job) = &this.transfer {
                    job.progress.cancel.store(true, Ordering::Relaxed);
                }
            })))
    }

    /// Speicher des ganzen Servers über der Adresszeile; ein Klick zeigt die einzelnen Festplatten.
    fn storage_view(&self, p: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        if self.disks.is_empty() {
            return None;
        }
        let (size, used, free) = self.disks.iter().fold((0, 0, 0), |(s, u, f), d| (s + d.size, u + d.used, f + d.free));
        let share = if size == 0 { 0. } else { used as f32 / size as f32 };
        let bar_color = |s: f32| if s > 0.9 { p.danger } else { p.accent };
        let bar = |s: f32| {
            div().h(px(6.)).w_full().rounded_full().bg(p.text.opacity(0.1)).child(div().h_full().rounded_full().bg(bar_color(s)).w(relative(s.clamp(0., 1.))))
        };
        let count = match self.disks.len() {
            1 => t("1 Festplatte").to_string(),
            n => tf!("{} Festplatten", n),
        };
        let hover = p.hover;
        let head = h_flex()
            .id("storage")
            .gap(px(12.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(10.))
            .bg(p.tile_bg)
            .border_1()
            .border_color(p.border)
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .child(Icon::new(L::HardDrive).size(px(16.)).text_color(p.accent))
            .child(div().flex_shrink_0().text_size(pt(12.5)).font_weight(FontWeight::SEMIBOLD).child(t("Speicher")))
            .child(div().w(px(180.)).flex_shrink_0().child(bar(share)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(pt(12.))
                    .text_color(p.text_secondary)
                    .child(SharedString::from(tf!("{} frei von {} · {}", format::bytes(free), format::bytes(size), count))),
            )
            .child(Icon::new(if self.disks_open { L::ChevronUp } else { L::ChevronDown }).size(px(14.)).text_color(p.text_tertiary))
            .on_click(cx.listener(|this, _, window, cx| {
                this.disks_open = !this.disks_open;
                if this.disks_open {
                    this.load_disks(window, cx);
                }
                cx.notify();
            }));
        let tiles = self.disks.iter().enumerate().map(|(i, d)| {
            let s = if d.size == 0 { 0. } else { d.used as f32 / d.size as f32 };
            let mount = d.mount.clone();
            h_flex()
                .id(("disk", i))
                .w(px(270.))
                .gap(px(12.))
                .p(px(10.))
                .rounded(px(10.))
                .cursor_pointer()
                .hover(move |st| st.bg(hover))
                .child(Icon::new(L::HardDrive).size(px(30.)).text_color(p.text_secondary))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(4.))
                        .child(div().truncate().text_size(pt(13.)).child(SharedString::from(d.label())))
                        .child(bar(s))
                        .child(div().truncate().text_size(pt(11.5)).text_color(p.text_secondary).child(SharedString::from(tf!("{} frei von {}", format::bytes(d.free), format::bytes(d.size)))))
                        .child(div().truncate().text_size(pt(11.)).text_color(p.text_tertiary).child(SharedString::from(format!("{} · {}", d.source, d.kind)))),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.disks_open = false;
                    this.open(mount.clone(), window, cx);
                }))
        });
        Some(
            v_flex()
                .gap(px(6.))
                .child(head)
                .when(self.disks_open, |d| d.child(h_flex().flex_wrap().gap(px(6.)).p(px(6.)).rounded(px(10.)).bg(p.tile_bg).children(tiles))),
        )
    }

    /// Rechtsklick-Menü; `row` = darauf geklickt, `None` = auf die freie Fläche
    fn open_menu(&self, row: Option<usize>, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let one = row.and_then(|i| self.entries.get(i)).filter(|_| self.selected.len() == 1).cloned();
        let any = !self.selected.is_empty();
        let rights = self.link.rights();
        let me = cx.entity().downgrade();
        // Jede Aktion läuft im Hauptfenster, sobald das Menü zu ist
        let item = |icon: L, label: &'static str, f: Box<dyn Fn(&mut Files, &mut Window, &mut Context<Files>)>| {
            let me = me.clone();
            menu::entry(icon, label, move |window, cx| {
                let _ = me.update(cx, |this, cx| f(this, window, cx));
            })
        };
        let mut m = Vec::new();
        if let Some(e) = &one {
            let name = e.name.clone();
            if e.dir {
                m.push(item(L::FolderOpen, t("Öffnen"), Box::new(move |this, window, cx| this.open(join(&this.path, &name), window, cx))));
            } else if remote::archive_kind(&e.name).is_none() && e.size <= remote::MAX_TEXT {
                m.push(item(L::FileText, t("Im Texteditor bearbeiten"), Box::new(move |this, window, cx| this.edit(name.clone(), window, cx))));
            }
            if !e.dir && remote::archive_kind(&e.name).is_some() && remote::can_run(&self.link) {
                let name = e.name.clone();
                m.push(item(L::PackageOpen, t("Hier entpacken"), Box::new(move |this, window, cx| this.extract(name.clone(), window, cx))));
            }
            if !m.is_empty() {
                m.push(Item::Line);
            }
        }
        if any {
            m.push(item(L::Scissors, t("Ausschneiden"), Box::new(|this, _, cx| this.set_clip(true, cx))));
            m.push(item(L::Copy, t("Kopieren"), Box::new(|this, _, cx| this.set_clip(false, cx))));
        }
        if self.clip.is_some() {
            let into = one.as_ref().filter(|e| e.dir).map(|e| join(&self.path, &e.name));
            let label = if into.is_some() { t("In diesen Ordner einfügen") } else { t("Einfügen") };
            m.push(item(L::ClipboardPaste, label, Box::new(move |this, window, cx| this.paste(into.clone(), window, cx))));
        }
        if any {
            m.push(item(L::FolderInput, t("Verschieben nach …"), Box::new(|this, window, cx| this.ask_move(window, cx))));
        }
        if let Some(e) = &one {
            let name = e.name.clone();
            m.push(item(L::Pencil, t("Umbenennen"), Box::new(move |this, window, cx| this.ask_name(Some(name.clone()), window, cx))));
        }
        if !m.is_empty() {
            m.push(Item::Line);
        }
        m.push(item(L::FolderPlus, t("Neuer Ordner"), Box::new(|this, window, cx| this.ask_name(None, window, cx))));
        if rights.console {
            let dir = one.as_ref().filter(|e| e.dir).map_or_else(|| self.path.clone(), |e| join(&self.path, &e.name));
            m.push(item(L::SquareTerminal, t("Im Terminal öffnen"), Box::new(move |_, _, cx| cx.emit(OpenTerminal(dir.clone())))));
        }
        if let Some(e) = one.as_ref().filter(|e| !e.dir && self.link.agent().is_some() && rights.autostart) {
            let (dir, file, executable) = (self.path.clone(), e.name.clone(), e.mode & 0o111 != 0);
            m.push(item(
                L::Cog,
                t("Zum Autostart"),
                Box::new(move |_, _, cx| cx.emit(ToAutostart { dir: dir.clone(), file: file.clone(), executable })),
            ));
        }
        if let Some(e) = &one {
            let path = join(&self.path, &e.name);
            m.push(item(L::Link, t("Pfad kopieren"), Box::new(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(path.clone())))));
        }
        if self.transfer.is_none() {
            m.push(Item::Line);
            m.push(if any {
                item(L::Download, t("Herunterladen"), Box::new(|this, window, cx| this.pick_download(window, cx)))
            } else {
                item(L::Upload, t("Hochladen"), Box::new(|this, window, cx| this.pick_upload(window, cx)))
            });
        }
        if any {
            let mut delete = item(
                L::Trash,
                t("Löschen"),
                Box::new(|this, _, cx| {
                    this.prompt = Some(Prompt::Delete(this.names()));
                    cx.notify();
                }),
            );
            if let Item::Entry { danger, .. } = &mut delete {
                *danger = true;
            }
            m.push(delete);
        }
        menu::open("files", m, 240., at, window, cx);
    }

    fn move_view(&self, m: &MoveTo, p: &Palette, cx: &mut Context<Self>) -> Div {
        let what = match m.paths.as_slice() {
            [one] => tf!("„{}“", one.rsplit('/').next().unwrap_or_default()),
            all => tf!("{} Einträge", all.len()),
        };
        v_flex()
            .absolute()
            .inset_0()
            .items_center()
            .justify_center()
            .bg(black().opacity(0.35))
            .occlude()
            .child(
                v_flex()
                    .id("move-dialog")
                    .w(px(480.))
                    .p(px(20.))
                    .gap(px(14.))
                    .rounded(px(16.))
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                        if ev.keystroke.key == "escape" {
                            this.move_to = None;
                            cx.notify();
                        }
                    }))
                    .child(h_flex().gap(px(10.)).child(Icon::new(L::FolderInput).size(px(20.)).text_color(p.accent)).child(crate::widgets::title(t("Verschieben"))))
                    .child(div().text_size(pt(13.)).text_color(p.text_secondary).child(SharedString::from(tf!("{} verschieben nach:", what))))
                    .child(Input::new(&m.input))
                    .child(div().text_size(pt(12.)).text_color(p.text_tertiary).child(t("Ganzer Pfad wie /home/alex/server, oder ein Ordner ab dem offenen Ordner. ~ ist dein Home-Ordner.")))
                    .children(m.error.clone().map(|e| notice(L::TriangleAlert, p.danger, tr(&e), p)))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                button("move-yes", Some(L::Check), if m.busy { t("Wird verschoben …") } else { t("Verschieben") }, Kind::Primary, !m.busy, p)
                                    .when(!m.busy, |d| d.on_click(cx.listener(|this, _, window, cx| this.do_move(window, cx)))),
                            )
                            .child(button("move-no", None, t("Abbrechen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
                                this.move_to = None;
                                cx.notify();
                            }))),
                    ),
            )
    }
}

impl Render for Files {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let (any, one, free) = (!self.selected.is_empty(), self.selected.len() == 1, self.transfer.is_none());
        let accent = p.accent;
        let bar = h_flex()
            .gap(px(8.))
            .child(
                icon_button("up", L::ArrowUp, &p)
                    .drag_over::<Dragged>(move |s, _, _, _| s.bg(accent.opacity(0.3)))
                    .on_drop(cx.listener(|this, d: &Dragged, window, cx| {
                        let to = parent(&this.path);
                        this.move_into(d.paths.clone(), to, window, cx);
                    }))
                    .on_click(cx.listener(|this, _, window, cx| this.open(parent(&this.path), window, cx))),
            )
            .child(icon_button("home", L::House, &p).on_click(cx.listener(|this, _, window, cx| this.open(".".into(), window, cx))))
            .child(icon_button("reload", L::RefreshCw, &p).on_click(cx.listener(|this, _, window, cx| {
                this.reload(window, cx);
                this.load_disks(window, cx);
            })))
            .child(div().flex_1().min_w_0().child(Input::new(&self.address)))
            .child(icon_button("hidden", if self.hidden { L::Eye } else { L::EyeOff }, &p).on_click(cx.listener(|this, _, window, cx| {
                this.hidden = !this.hidden;
                this.reload(window, cx);
            })))
            .child(icon_button("mkdir", L::FolderPlus, &p).on_click(cx.listener(|this, _, window, cx| this.ask_name(None, window, cx))))
            .child(button("upload", Some(L::Upload), t("Hochladen"), Kind::Primary, free, &p).when(free, |d| d.on_click(cx.listener(|this, _, window, cx| this.pick_upload(window, cx)))));
        let program = self.selected.first().and_then(|i| self.entries.get(*i)).filter(|e| one && !e.dir);
        let program = program.filter(|_| self.link.agent().is_some() && self.link.rights().autostart).map(|e| (e.name.clone(), e.mode & 0o111 != 0));
        let status = match (&self.busy, self.loading, self.selected.len()) {
            (Some(b), _, _) => b.to_string(),
            (_, true, _) => t("Wird geladen …").to_string(),
            (_, _, 0) => tf!("{} Einträge · Rechtsklick für mehr · Dateien zum Hochladen hier hineinziehen", self.entries.len()),
            (_, _, n) => tf!("{} von {} ausgewählt · zum Verschieben auf einen Ordner ziehen", n, self.entries.len()),
        };
        let actions = h_flex()
            .h(px(32.))
            .gap(px(8.))
            .child(div().flex_1().min_w_0().truncate().text_size(pt(12.)).text_color(if self.busy.is_some() { p.accent } else { p.text_tertiary }).child(SharedString::from(status)))
            .when_some(program, |d, (file, executable)| {
                d.child(button("autostart", Some(L::Cog), t("Zum Autostart"), Kind::Plain, true, &p).on_click(cx.listener(move |this, _, _, cx| {
                    cx.emit(ToAutostart { dir: this.path.clone(), file: file.clone(), executable });
                })))
            })
            .when(one, |d| {
                d.child(button("rename", Some(L::Pencil), t("Umbenennen"), Kind::Plain, true, &p).on_click(cx.listener(|this, _, window, cx| {
                    let name = this.names().pop();
                    this.ask_name(name, window, cx);
                })))
            })
            .when(any && free, |d| {
                d.child(button("download", Some(L::Download), t("Herunterladen"), Kind::Plain, true, &p).on_click(cx.listener(|this, _, window, cx| this.pick_download(window, cx))))
                    .child(button("delete", Some(L::Trash), t("Löschen"), Kind::Danger, true, &p).on_click(cx.listener(|this, _, _, cx| {
                        this.prompt = Some(Prompt::Delete(this.names()));
                        cx.notify();
                    })))
            });
        let error = self.error.clone().map(|e| {
            notice(L::TriangleAlert, p.danger, tr(&e), &p).id("error").cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            }))
        });
        let prompt = self.prompt.as_ref().map(|q| self.prompt_view(q, &p, cx));
        let offer = self.offer_view(&p, cx);
        let transfer = self.transfer.as_ref().map(|t| self.transfer_view(t, &p, cx));
        let storage = self.storage_view(&p, cx);
        let dialog = self.move_to.as_ref().map(|m| self.move_view(m, &p, cx));
        let list = div()
            .id("drop")
            .relative()
            .flex_1()
            .min_h_0()
            .rounded(px(10.))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| this.key(ev, window, cx)))
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(accent.opacity(0.12)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.upload(paths.paths().to_vec(), false, window, cx)))
            .on_mouse_down(MouseButton::Right, cx.listener(|this, ev: &MouseDownEvent, window, cx| this.right_click(None, ev.position, window, cx)))
            .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| {
                // Klick auf die freie Fläche unter den Zeilen
                window.focus(&this.focus, cx);
                if !ev.modifiers().control && !ev.modifiers().shift {
                    this.selected.clear();
                }
                cx.notify();
            }))
            .map(|d| {
                if self.entries.is_empty() && !self.loading {
                    return d.child(div().p(px(24.)).text_center().text_color(p.text_tertiary).child(t("Dieser Ordner ist leer.")));
                }
                d.child(
                    uniform_list("files", self.entries.len(), cx.processor(move |this, range, _, cx| this.rows(range, &p, cx)))
                        .track_scroll(&self.scroll)
                        .size_full(),
                )
                .child(Scrollbar::vertical(&self.scroll).id("files-scrollbar"))
            });
        v_flex()
            .relative()
            .size_full()
            .px(px(18.))
            .pt(px(12.))
            .pb(px(12.))
            .gap(px(10.))
            .children(storage)
            .child(bar)
            .child(actions)
            .children(offer)
            .children(prompt)
            .children(error)
            .children(transfer)
            .child(list)
            .children(dialog)
    }
}
