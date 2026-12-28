//! Konsole: eine SSH-Sitzung oder das Terminal eines Dienstes. Die Auswertung der Steuerzeichen übernimmt alacritty_terminal, hier wird nur gezeichnet und getippt.

use crate::lang::t;
use crate::keys::{self, TextSink};
use crate::link::{Link, RUNTIME};
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, button};
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as Cell, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, Rgb};
use futures::StreamExt as _;
use futures::channel::mpsc as ui;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use russh::ChannelMsg;
use rustrack_shared::NOT_RUNNING;
use rustrack_shared::protocol::{CONSOLE_DATA, CONSOLE_SIZE, console_frame};
use rustrack_shared::{Op, Reply};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const FONT_SIZE: f32 = 14.;
const PAD: f32 = 10.;

/// Was in der Konsole läuft
#[derive(Clone, PartialEq)]
pub enum Source {
    Shell,
    /// `pid`: Hauptprozess, mit dem zuletzt verbunden wurde
    Service { unit: String, pid: u32 },
}

enum Output {
    /// verbunden; `false` = nur ansehen
    Open(bool),
    Data(Vec<u8>),
}

enum Input {
    Data(Vec<u8>),
    Resize(u32, u32),
}

/// Antworten des Terminals an den Server, z. B. die Cursor-Position
#[derive(Clone, Default)]
struct Replies(Arc<Mutex<Vec<u8>>>);

impl EventListener for Replies {
    fn send_event(&self, e: Event) {
        // Andere Wünsche des Servers, etwa an die Zwischenablage, werden absichtlich nicht erfüllt
        if let Event::PtyWrite(s) = e {
            self.0.lock().unwrap().extend_from_slice(s.as_bytes());
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Grid {
    cols: usize,
    rows: usize,
}

impl Dimensions for Grid {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct Terminal {
    link: Link,
    source: Source,
    can_type: bool,
    term: Term<Replies>,
    parser: Processor,
    replies: Replies,
    input: mpsc::UnboundedSender<Input>,
    grid: Grid,
    cell: Size<Pixels>,
    bounds: Bounds<Pixels>,
    focus: FocusHandle,
    ended: Option<SharedString>,
    selecting: bool,
    scroll_rest: f32,
    /// Ordner, in dem die Shell beginnt (`None` = Home-Ordner)
    dir: Option<String>,
}

async fn shell(link: Link, dir: Option<String>, grid: Grid, mut rx: mpsc::UnboundedReceiver<Input>, out: &ui::UnboundedSender<Output>) -> anyhow::Result<()> {
    let mut ch = link.ssh().channel_open_session().await?;
    ch.request_pty(false, "xterm-256color", grid.cols as u32, grid.rows as u32, 0, 0, &[]).await?;
    match dir {
        // Erst in den Ordner wechseln, dann dieselbe Login-Shell wie sonst starten
        Some(d) => {
            let q = crate::connect::quote(&d);
            let gone = crate::connect::quote(crate::lang::t("Den Ordner gibt es nicht mehr."));
            ch.exec(false, format!("cd -- {q} 2>/dev/null || echo {gone}; exec \"${{SHELL:-/bin/sh}}\" -l")).await?
        }
        None => ch.request_shell(false).await?,
    }
    let _ = out.unbounded_send(Output::Open(true));
    loop {
        tokio::select! {
            i = rx.recv() => match i {
                None => return Ok(ch.close().await?),
                Some(Input::Data(d)) => ch.data(&d[..]).await?,
                Some(Input::Resize(c, r)) => ch.window_change(c, r, 0, 0).await?,
            },
            m = ch.wait() => match m {
                Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                    if out.unbounded_send(Output::Data(data.to_vec())).is_err() {
                        return Ok(());
                    }
                }
                Some(_) => {}
                None => return Ok(()),
            }
        }
    }
}

async fn service(link: Link, unit: String, grid: Grid, mut rx: mpsc::UnboundedReceiver<Input>, out: &ui::UnboundedSender<Output>) -> anyhow::Result<()> {
    let (reply, mut r, mut w) = link.open(Op::ConsoleOpen { unit }).await?;
    let Reply::Console { input } = reply else { anyhow::bail!(t("unerwartete Antwort des Agents")) };
    let size = |c: u32, r: u32| console_frame(CONSOLE_SIZE, &[(c as u16).to_be_bytes(), (r as u16).to_be_bytes()].concat());
    w.write_all(&size(grid.cols as u32, grid.rows as u32)).await?;
    let _ = out.unbounded_send(Output::Open(input));
    let mut buf = vec![0; 32 * 1024];
    loop {
        tokio::select! {
            i = rx.recv() => match i {
                None => return Ok(()),
                Some(Input::Data(d)) => for part in d.chunks(32 * 1024) {
                    w.write_all(&console_frame(CONSOLE_DATA, part)).await?;
                },
                Some(Input::Resize(c, r)) => w.write_all(&size(c, r)).await?,
            },
            n = r.read(&mut buf) => {
                let n = n?;
                if n == 0 || out.unbounded_send(Output::Data(buf[..n].to_vec())).is_err() {
                    return Ok(());
                }
            }
        }
    }
}

/// Was das Mausrad bewirkt
#[derive(Clone, Copy, PartialEq, Debug)]
enum Wheel {
    /// Das Programm will das Rad selbst, z. B. Codex, htop oder vim mit Maus
    Report,
    /// Vollbild-Programme wie less und nano haben keinen Verlauf: das Rad bewegt dort den Cursor
    Arrows,
    /// Im Verlauf der Konsole blättern
    History,
}

fn wheel(mode: TermMode) -> Wheel {
    if mode.intersects(TermMode::MOUSE_MODE) {
        Wheel::Report
    } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        Wheel::Arrows
    } else {
        Wheel::History
    }
}

/// Meldung an das Programm: Das Rad drehte sich über dieser Zelle (ab 0 gezählt).
fn wheel_report(mode: TermMode, up: bool, col: usize, row: usize, m: &Modifiers) -> Vec<u8> {
    let button = if up { 64u8 } else { 65 } + if m.shift { 4 } else { 0 } + if m.alt { 8 } else { 0 } + if m.control { 16 } else { 0 };
    if mode.contains(TermMode::SGR_MOUSE) {
        return format!("\x1b[<{button};{};{}M", col + 1, row + 1).into_bytes();
    }
    // Die alte Schreibweise hat je Wert ein Byte und reicht deshalb nur bis Spalte 223
    let byte = |n: usize| 33 + n.min(222) as u8;
    vec![0x1b, b'[', b'M', 32 + button, byte(col), byte(row)]
}

/// Strg+C, Strg+D, Strg+Z und Strg+\ würden in einem Dienst den ganzen Server beenden oder anhalten. Dafür gibt es „Stoppen“.
fn harmless(data: &[u8]) -> bool {
    !matches!(data, [3 | 4 | 26 | 28])
}

impl Terminal {
    pub fn new(link: Link, source: Source, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_in(link, source, None, window, cx)
    }

    pub fn new_in(link: Link, source: Source, dir: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let grid = Grid { cols: 80, rows: 24 };
        let replies = Replies::default();
        let mut this = Terminal {
            link,
            source,
            can_type: false,
            term: Term::new(Config::default(), &grid, replies.clone()),
            parser: Processor::new(),
            replies,
            input: mpsc::unbounded_channel().0,
            grid,
            cell: size(px(8.), px(18.)),
            bounds: Bounds::default(),
            focus: cx.focus_handle(),
            ended: None,
            selecting: false,
            scroll_rest: 0.,
            dir,
        };
        this.restart(window, cx);
        this
    }

    fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.term = Term::new(Config::default(), &self.grid, self.replies.clone());
        window.focus(&self.focus, cx);
        self.start(cx);
    }

    /// Meldet den laufenden Hauptprozess. Ist es ein neuer und die Konsole getrennt, verbindet sie sich und behält ihren Text.
    pub fn service_pid(&mut self, now: u32, cx: &mut Context<Self>) {
        if let Source::Service { pid, .. } = &mut self.source
            && self.ended.is_some()
            && now != 0
            && *pid != now
        {
            *pid = now;
            self.start(cx);
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.parser = Processor::new();
        self.ended = None;
        let (tx, rx) = mpsc::unbounded_channel();
        let (out, mut chunks) = ui::unbounded::<Output>();
        let (end, ended) = tokio::sync::oneshot::channel();
        let (link, grid, source, dir) = (self.link.clone(), self.grid, self.source.clone(), self.dir.clone());
        RUNTIME.spawn(async move {
            let (r, done) = match source {
                Source::Shell => (shell(link, dir, grid, rx, &out).await, t("Die Sitzung ist beendet.")),
                Source::Service { unit, .. } => (service(link, unit, grid, rx, &out).await, ""),
            };
            let _ = end.send(r.err().map_or(done.to_string(), |e| format!("{e:#}")));
        });
        self.input = tx;
        cx.spawn(async move |this, cx| {
            while let Some(chunk) = chunks.next().await {
                let mut data = match chunk {
                    Output::Data(d) => d,
                    Output::Open(can_type) => {
                        let shown = this.update(cx, |t, cx| {
                            t.can_type = can_type;
                            // Seit dem Verbindungsaufbau kann das Fenster schon eine andere Größe haben
                            let _ = t.input.send(Input::Resize(t.grid.cols as u32, t.grid.rows as u32));
                            cx.notify();
                        });
                        if shown.is_err() {
                            return;
                        }
                        continue;
                    }
                };
                // Alles, was schon da ist, zusammen verarbeiten: sonst zeichnet viel Ausgabe unnötig oft
                while data.len() < 1 << 20
                    && let Ok(Output::Data(more)) = chunks.try_recv()
                {
                    data.extend(more);
                }
                if this.update(cx, |t, cx| t.feed(&data, cx)).is_err() {
                    return;
                }
            }
            let why = ended.await.unwrap_or_default();
            let _ = this.update(cx, |t, cx| {
                t.ended = Some(why.into());
                t.can_type = false;
                if t.source != Source::Shell {
                    // Falls der Dienst in einem Vollbild-Programm oder mit versteckter Schreibmarke aufhörte
                    t.parser.advance(&mut t.term, b"\x1b[?1049l\x1b[?25h\x1b[0m\r\n");
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn feed(&mut self, data: &[u8], cx: &mut Context<Self>) {
        self.parser.advance(&mut self.term, data);
        let reply = std::mem::take(&mut *self.replies.0.lock().unwrap());
        // In eine Dienst-Konsole schauen vielleicht mehrere, und der gemerkte Verlauf enthält alte Anfragen: Dort nie antworten
        if !reply.is_empty() && self.source == Source::Shell {
            self.send(reply);
        }
        cx.notify();
    }

    fn send(&self, data: Vec<u8>) {
        if self.can_type && (self.source == Source::Shell || harmless(&data)) {
            let _ = self.input.send(Input::Data(data));
        }
    }

    fn type_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.term.scroll_display(Scroll::Bottom);
        self.term.selection = None;
        self.send(text.replace('\n', "\r").into_bytes());
        cx.notify();
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else { return };
        // Steuerzeichen aus der Zwischenablage könnten das Ende des Einfügens vortäuschen und Befehle auslösen
        let clean: String = text.replace("\r\n", "\n").chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
        let clean = clean.replace('\n', "\r");
        let bracketed = self.term.mode().contains(TermMode::BRACKETED_PASTE);
        self.send(if bracketed { format!("\x1b[200~{clean}\x1b[201~") } else { clean }.into_bytes());
        cx.notify();
    }

    /// Kopiert die Auswahl; `false`, wenn nichts ausgewählt ist.
    fn copy(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.term.selection_to_string().filter(|t| !t.is_empty()) else { return false };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.term.selection = None;
        cx.notify();
        true
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        if ev.prefer_character_input {
            return;
        }
        if self.ended.is_some() {
            if k.key == "enter" && self.source == Source::Shell {
                cx.stop_propagation();
                self.restart(window, cx);
            }
            return;
        }
        let m = &k.modifiers;
        if m.control && m.shift && matches!(k.key.as_str(), "c" | "v") {
            cx.stop_propagation();
            if k.key == "c" {
                self.copy(cx);
            } else {
                self.paste(cx);
            }
            return;
        }
        if m.shift && matches!(k.key.as_str(), "pageup" | "pagedown") {
            cx.stop_propagation();
            self.term.scroll_display(if k.key == "pageup" { Scroll::PageUp } else { Scroll::PageDown });
            cx.notify();
            return;
        }
        if let Some(b) = keys::terminal_bytes(&k.key, m, self.term.mode().contains(TermMode::APP_CURSOR)) {
            cx.stop_propagation();
            self.term.scroll_display(Scroll::Bottom);
            self.term.selection = None;
            self.send(b);
            cx.notify();
        }
    }

    fn on_wheel(&mut self, ev: &ScrollEvent, cx: &mut Context<Self>) {
        let mode = *self.term.mode();
        // Wo niemand tippen darf oder nichts mehr läuft, kommt auch vom Rad nichts an
        let wheel = if self.can_type { wheel(mode) } else { Wheel::History };
        let lines = match ev.delta {
            ScrollDelta::Lines(p) => p.y * 3.,
            ScrollDelta::Pixels(p) => p.y / self.cell.height,
        };
        // Programme gehen je Meldung selbst eine oder mehrere Zeilen weiter: eine Meldung je Zeile, die Windows vorgibt (meist drei je Raste)
        self.scroll_rest += if wheel == Wheel::Report { lines / 3. } else { lines };
        // Eine Raste kommt in Bruchteilen an, die zusammen knapp unter der ganzen Zahl liegen können
        let steps = (self.scroll_rest + 0.01_f32.copysign(self.scroll_rest)).trunc();
        self.scroll_rest -= steps;
        let n = steps as i32;
        if n == 0 {
            return;
        }
        let times = n.unsigned_abs() as usize;
        match wheel {
            Wheel::Report => {
                let (at, _) = self.cell_at(ev.position);
                let row = at.line.0 + self.term.grid().display_offset() as i32;
                self.send(wheel_report(mode, n > 0, at.column.0, row as usize, &ev.modifiers).repeat(times));
            }
            Wheel::Arrows => {
                let key = if n > 0 { "up" } else { "down" };
                let one = keys::terminal_bytes(key, &Modifiers::default(), mode.contains(TermMode::APP_CURSOR)).unwrap_or_default();
                self.send(one.repeat(times));
            }
            Wheel::History => self.term.scroll_display(Scroll::Delta(n)),
        }
        cx.notify();
    }

    fn cell_at(&self, p: Point<Pixels>) -> (Cell, Side) {
        let x = ((p.x - self.bounds.left()) / self.cell.width).max(0.);
        let y = ((p.y - self.bounds.top()) / self.cell.height).max(0.);
        let col = (x as usize).min(self.grid.cols - 1);
        let row = (y as usize).min(self.grid.rows - 1) as i32 - self.term.grid().display_offset() as i32;
        (Cell::new(Line(row), Column(col)), if x.fract() < 0.5 { Side::Left } else { Side::Right })
    }

    fn set_size(&mut self, bounds: Bounds<Pixels>, cell: Size<Pixels>) {
        (self.bounds, self.cell) = (bounds, cell);
        let grid = Grid {
            cols: ((bounds.size.width / cell.width) as usize).clamp(10, 500),
            rows: ((bounds.size.height / cell.height) as usize).clamp(3, 300),
        };
        if grid != self.grid {
            self.grid = grid;
            self.term.resize(grid);
            let _ = self.input.send(Input::Resize(grid.cols as u32, grid.rows as u32));
        }
    }
}

struct Look {
    dark: bool,
    text: Hsla,
    accent: Hsla,
}

impl Look {
    fn color(&self, c: Color) -> Hsla {
        // Dunkle und helle Fassung derselben 16 Farben, beide gut lesbar auf der jeweiligen Fläche
        const DARK: [u32; 16] = [
            0x3B3B3B, 0xF7768E, 0x7FD88F, 0xE5C07B, 0x7AA2F7, 0xC792EA, 0x5CCFE6, 0xD0D0D0, 0x7A7A7A, 0xFF99A4, 0xA6E3A1, 0xF9E2AF, 0x9CBDFF, 0xE0B0FF,
            0x8BE9FD, 0xFFFFFF,
        ];
        const LIGHT: [u32; 16] = [
            0x1F1F1F, 0xC42B1C, 0x0F7B0F, 0x8A5A00, 0x1F5FBF, 0x8E3BA8, 0x0B7285, 0x6B6B6B, 0x5A5A5A, 0xA4262C, 0x0B6A0B, 0x7A4F00, 0x005FB8, 0x7A2E93,
            0x005B70, 0x2B2B2B,
        ];
        let base = |i: usize| if self.dark { DARK[i] } else { LIGHT[i] };
        let hex = match c {
            Color::Spec(Rgb { r, g, b }) => u32::from_be_bytes([0, r, g, b]),
            Color::Indexed(i) => match i {
                0..=15 => base(i.into()),
                16..=231 => {
                    let step = |v: u8| if v == 0 { 0u32 } else { 55 + 40 * u32::from(v) };
                    let i = i - 16;
                    step(i / 36) << 16 | step(i / 6 % 6) << 8 | step(i % 6)
                }
                _ => (8 + 10 * (u32::from(i) - 232)) * 0x010101,
            },
            Color::Named(n) => match n {
                NamedColor::Cursor => return self.accent,
                NamedColor::Background => return if self.dark { rgb(0x1A1A1A).into() } else { rgb(0xFAFAFA).into() },
                n if (n as usize) < 16 => base(n as usize),
                NamedColor::DimForeground => return self.text.opacity(0.6),
                n if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&(n as usize)) => {
                    base(n as usize - NamedColor::DimBlack as usize)
                }
                _ => return self.text,
            },
        };
        rgb(hex).into()
    }
}

fn mono() -> Font {
    let dir = std::path::Path::new(r"C:\Windows\Fonts");
    font(if dir.join("CascadiaMono.ttf").exists() {
        "Cascadia Mono"
    } else if cfg!(windows) {
        "Consolas"
    } else {
        "monospace"
    })
}

type Runs = Vec<(ShapedLine, Vec<(usize, usize, Hsla)>)>;

impl Terminal {
    fn shape(&self, look: &Look, window: &Window) -> Runs {
        let content = self.term.renderable_content();
        let offset = content.display_offset as i32;
        let base = mono();
        let mut rows: Vec<(String, Vec<TextRun>, Vec<(usize, usize, Hsla)>)> = vec![Default::default(); self.grid.rows];
        for c in content.display_iter {
            let Some((text, runs, fills)) = usize::try_from(c.point.line.0 + offset).ok().and_then(|r| rows.get_mut(r)) else { continue };
            let f = c.flags;
            let (mut fg, mut bg) = (look.color(c.fg), (c.bg != Color::Named(NamedColor::Background)).then(|| look.color(c.bg)));
            if f.contains(Flags::INVERSE) {
                (fg, bg) = (look.color(c.bg), Some(look.color(c.fg)));
            }
            if f.contains(Flags::DIM) {
                fg = fg.opacity(0.6);
            }
            if content.selection.is_some_and(|s| s.contains(c.point)) {
                bg = Some(look.accent.opacity(0.35));
            }
            let col = c.point.column.0;
            if let Some(bg) = bg {
                match fills.last_mut() {
                    Some(l) if l.1 == col && l.2 == bg => l.1 += 1,
                    _ => fills.push((col, col + 1, bg)),
                }
            }
            let hidden = f.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER | Flags::HIDDEN) || c.c.is_control();
            let ch = if hidden { ' ' } else { c.c };
            text.push(ch);
            let run = TextRun {
                len: ch.len_utf8(),
                font: Font {
                    weight: if f.contains(Flags::BOLD) { FontWeight::BOLD } else { base.weight },
                    style: if f.contains(Flags::ITALIC) { FontStyle::Italic } else { base.style },
                    ..base.clone()
                },
                color: fg,
                background_color: None,
                underline: f.intersects(Flags::ALL_UNDERLINES).then(|| UnderlineStyle { thickness: px(1.), color: Some(fg), wavy: false }),
                strikethrough: f.contains(Flags::STRIKEOUT).then(|| StrikethroughStyle { thickness: px(1.), color: Some(fg) }),
            };
            match runs.last_mut() {
                Some(l) if l.font == run.font && l.color == run.color && l.underline == run.underline && l.strikethrough == run.strikethrough => {
                    l.len += run.len
                }
                _ => runs.push(run),
            }
        }
        rows.into_iter()
            .map(|(text, runs, fills)| (window.text_system().shape_line(text.into(), px(FONT_SIZE), &runs, Some(self.cell.width)), fills))
            .collect()
    }
}

impl Render for Terminal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dark = cx.theme().mode.is_dark();
        let p = Palette::current(cx);
        let (entity, focus) = (cx.entity(), self.focus.clone());
        let screen = canvas(
            {
                let entity = entity.clone();
                move |bounds, window, cx| {
                    let ts = window.text_system();
                    let id = ts.resolve_font(&mono());
                    let w = ts.advance(id, px(FONT_SIZE), 'm').map_or(px(8.), |s| s.width);
                    entity.update(cx, |t, _| t.set_size(bounds, size(w, px((FONT_SIZE * 1.3).round()))));
                    entity.read(cx).shape(&Look { dark, text: p.text, accent: p.accent }, window)
                }
            },
            move |bounds, rows, window, cx| {
                let t = entity.read(cx);
                let (cell, focused) = (t.cell, focus.is_focused(window));
                let at = |col: usize, row: usize| point(bounds.left() + cell.width * col as f32, bounds.top() + cell.height * row as f32);
                let content = t.term.renderable_content();
                let cursor = usize::try_from(content.cursor.point.line.0 + content.display_offset as i32)
                    .ok()
                    .filter(|r| *r < t.grid.rows && content.mode.contains(TermMode::SHOW_CURSOR) && t.ended.is_none());
                let cursor = cursor.map(|r| Bounds::new(at(content.cursor.point.column.0, r), cell));
                for (i, (line, fills)) in rows.iter().enumerate() {
                    for (a, b, color) in fills {
                        window.paint_quad(fill(Bounds::new(at(*a, i), size(cell.width * (b - a) as f32, cell.height)), *color));
                    }
                    if let Some(c) = cursor.filter(|c| c.top() == at(0, i).y) {
                        if focused {
                            window.paint_quad(fill(c, p.accent.opacity(0.6)));
                        } else {
                            window.paint_quad(outline(c, p.accent.opacity(0.6), BorderStyle::Solid));
                        }
                    }
                    let _ = line.paint(at(0, i), cell.height, TextAlign::Left, None, window, cx);
                }
                let sink = TextSink {
                    cursor: cursor.unwrap_or(bounds),
                    on_text: Rc::new({
                        let entity = entity.clone();
                        move |text, _, cx| entity.update(cx, |t, cx| t.type_text(text, cx))
                    }),
                };
                window.handle_input(&focus, sink, cx);
            },
        )
        .size_full();
        v_flex()
            .size_full()
            .child(
                div()
                    .id("terminal")
                    .key_context(keys::CONTEXT)
                    .track_focus(&self.focus)
                    .flex_1()
                    .min_h_0()
                    .m(px(12.))
                    .mt(px(4.))
                    .p(px(PAD))
                    .rounded(px(12.))
                    .bg(if dark { black().opacity(0.35) } else { white().opacity(0.6) })
                    .border_1()
                    .border_color(p.border)
                    .cursor_text()
                    .on_key_down(cx.listener(Self::on_key))
                    .on_scroll(cx.listener(|t, ev, _, cx| t.on_wheel(ev, cx)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|t, ev: &MouseDownEvent, window, cx| {
                            window.focus(&t.focus, cx);
                            let (c, side) = t.cell_at(ev.position);
                            let ty = match ev.click_count {
                                1 => SelectionType::Simple,
                                2 => SelectionType::Semantic,
                                _ => SelectionType::Lines,
                            };
                            t.term.selection = Some(Selection::new(ty, c, side));
                            t.selecting = true;
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(cx.listener(|t, ev: &MouseMoveEvent, _, cx| {
                        if t.selecting && ev.pressed_button == Some(MouseButton::Left) {
                            let (c, side) = t.cell_at(ev.position);
                            if let Some(s) = &mut t.term.selection {
                                s.update(c, side);
                            }
                            cx.notify();
                        }
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(|t, _, _, _| t.selecting = false))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|t, _, window, cx| {
                            window.focus(&t.focus, cx);
                            if !t.copy(cx) {
                                t.paste(cx);
                            }
                        }),
                    )
                    .child(screen),
            )
            .when(!self.can_type && self.ended.is_none(), |d| {
                let text = if self.source == Source::Shell { t("Verbindet …") } else { t("Nur ansehen: Dieser Account darf hier keine Befehle eingeben.") };
                d.child(div().px(px(18.)).pb(px(12.)).text_size(pt(13.)).text_color(p.text_secondary).child(text))
            })
            // Dass ein Dienst nicht läuft, sagt schon die Leiste darunter
            .when_some(self.ended.clone().filter(|w| !w.is_empty() && *w != NOT_RUNNING), |d, why| {
                d.child(
                    gpui_kit::component::h_flex()
                        .px(px(18.))
                        .pb(px(12.))
                        .gap(px(12.))
                        .child(div().flex_1().text_size(pt(13.)).text_color(p.text_secondary).child(why))
                        .when(self.source == Source::Shell, |d| {
                            d.child(
                                button("again", Some(L::RotateCw), t("Neue Sitzung"), Kind::Primary, true, &p)
                                    .on_click(cx.listener(|t, _, window, cx| t.restart(window, cx))),
                            )
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, Grid, Modifiers, Processor, Replies, Term, TermMode, Wheel, wheel, wheel_report};

    fn mode_after(bytes: &[u8]) -> TermMode {
        let mut term = Term::new(Config::default(), &Grid { cols: 80, rows: 24 }, Replies::default());
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, bytes);
        *term.mode()
    }

    #[test]
    fn the_wheel_goes_where_the_program_wants_it() {
        assert_eq!(wheel(mode_after(b"")), Wheel::History);
        // less und nano
        assert_eq!(wheel(mode_after(b"\x1b[?1049h")), Wheel::Arrows);
        // Vollbild, aber ausdrücklich keine Pfeiltasten
        assert_eq!(wheel(mode_after(b"\x1b[?1049h\x1b[?1007l")), Wheel::History);
        // So startet Codex 0.180; mit Pfeiltasten blätterte es durch die alten Eingaben
        let codex = mode_after(b"\x1b[?1049h\x1b[?1007l\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h");
        assert_eq!(wheel(codex), Wheel::Report);
        assert_eq!(wheel_report(codex, true, 19, 9, &Modifiers::default()), b"\x1b[<64;20;10M");
        assert_eq!(wheel_report(codex, false, 0, 0, &Modifiers::control()), b"\x1b[<81;1;1M");
        assert_eq!(wheel_report(mode_after(b"\x1b[?1000h"), true, 0, 300, &Modifiers::default()), [0x1b, b'[', b'M', 96, 33, 255]);
        // Danach ist alles wie vorher
        assert_eq!(wheel(mode_after(b"\x1b[?1049h\x1b[?1000h\x1b[?1000l\x1b[?1049l")), Wheel::History);
    }
}
