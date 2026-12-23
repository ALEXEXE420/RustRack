//! Konsolen der eigenen Dienste, z. B. von Spieleservern.
//!
//! systemd startet so einen Dienst als `rustrack-agent console "<Befehl>"`. Dieser kleine Prozess läuft als der User des Dienstes,
//! gibt dem Befehl ein Terminal, merkt sich die letzten Ausgaben und lauscht auf einem Socket, an den nur dieser User und root
//! kommen. Der Dienst hängt so weder am Agent noch an einem offenen Fenster. Der Agent prüft die Rechte und reicht weiter.

use crate::accounts::{self, Who};
use crate::{serve, sys};
use anyhow::{Context, Result};
use rustrack_shared::{AGENT_PATH, NOT_RUNNING};
use rustrack_shared::protocol::{AuditKind, CONSOLE_DATA, CONSOLE_SIZE, console_frame, read_console_frame};
use rustrack_shared::services::{PREFIX, Spec, valid_unit};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const HISTORY: usize = 256 * 1024;
const MAX_VIEWERS: usize = 32;
const SOCKET: &str = "console.sock";
static STOPPING: AtomicBool = AtomicBool::new(false);
static WRITERS: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------- im Dienst

#[derive(Default)]
struct Hub {
    history: Vec<u8>,
    viewers: Vec<SyncSender<Arc<[u8]>>>,
}

impl Hub {
    fn add(&mut self, data: &[u8]) {
        self.history.extend_from_slice(data);
        if self.history.len() > 2 * HISTORY {
            // an einem Zeilenende abschneiden, damit keine Steuerzeichen halbiert werden
            let from = self.history.len() - HISTORY;
            let cut = self.history[from..].iter().position(|b| *b == b'\n').map_or(from, |i| from + i + 1);
            self.history.drain(..cut);
        }
        // Wer nicht mitkommt, fliegt heraus: Ein hängendes Fenster darf nie den Spieleserver bremsen
        let chunk: Arc<[u8]> = data.into();
        self.viewers.retain(|v| v.try_send(chunk.clone()).is_ok());
    }
}

fn lock(h: &Mutex<Hub>) -> MutexGuard<'_, Hub> {
    h.lock().unwrap_or_else(|p| p.into_inner())
}

/// Macht aus der Terminal-Ausgabe lesbare Zeilen für das Protokoll (Journal).
#[derive(Default)]
struct Plain {
    line: Vec<u8>,
    escape: Escape,
    back: bool,
}

#[derive(Default, PartialEq)]
enum Escape {
    #[default]
    No,
    Start,
    /// ESC [ … bis zu einem Buchstaben
    Csi,
    /// ESC ] … bis BEL oder ESC \
    Osc,
    /// ein weiteres Zeichen, z. B. ESC ( B
    One,
}

impl Plain {
    fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) {
        for &b in data {
            match self.escape {
                Escape::No => {}
                Escape::Start => {
                    self.escape = match b {
                        b'[' => Escape::Csi,
                        b']' | b'P' => Escape::Osc,
                        b'(' | b')' | b'#' => Escape::One,
                        _ => Escape::No,
                    };
                    continue;
                }
                Escape::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.escape = Escape::No;
                    }
                    continue;
                }
                Escape::Osc if b == 0x1b => {
                    self.escape = Escape::One;
                    continue;
                }
                Escape::Osc => {
                    if b == 7 {
                        self.escape = Escape::No;
                    }
                    continue;
                }
                Escape::One => {
                    self.escape = Escape::No;
                    continue;
                }
            }
            match b {
                0x1b => self.escape = Escape::Start,
                b'\n' => self.flush(out),
                b'\r' => self.back = true,
                8 => drop(self.line.pop()),
                0..=8 | 10..=31 | 127 => {}
                _ => {
                    // Nach einem Wagenrücklauf überschreibt der neue Text die Zeile, etwa eine Eingabezeile „> “
                    if std::mem::take(&mut self.back) {
                        self.line.clear();
                    }
                    self.line.push(b);
                    if self.line.len() >= 8192 {
                        self.flush(out);
                    }
                }
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        self.back = false;
        if !self.line.is_empty() {
            out.append(&mut self.line);
            out.push(b'\n');
        }
    }
}

extern "C" fn on_signal(s: libc::c_int) {
    if s == libc::SIGTERM {
        STOPPING.store(true, Ordering::SeqCst);
    }
}

fn check(r: libc::c_int) -> std::io::Result<libc::c_int> {
    if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(r) }
}

fn resize(master: &File, cols: u16, rows: u16) {
    let size = libc::winsize { ws_row: rows.clamp(3, 300), ws_col: cols.clamp(10, 500), ws_xpixel: 0, ws_ypixel: 0 };
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &raw const size) };
}

/// Öffnet ein Terminal und macht es zu dem dieser Sitzung. Der Prozess hier bleibt ihr Kopf: Endet der Befehl, bekommt der
/// Rest (etwa ein Spieleserver, der noch speichert) so kein SIGHUP.
fn terminal() -> std::io::Result<(File, File)> {
    unsafe {
        for s in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            // Handler statt „ignorieren“: Das Ignorieren würde der Befehl erben
            let mut a: libc::sigaction = std::mem::zeroed();
            a.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            a.sa_flags = libc::SA_RESTART;
            check(libc::sigaction(s, &a, std::ptr::null_mut()))?;
        }
        libc::setsid(); // unter systemd schon geschehen
        let master = File::from_raw_fd(check(libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC))?);
        check(libc::grantpt(master.as_raw_fd()))?;
        check(libc::unlockpt(master.as_raw_fd()))?;
        let mut name = [0 as libc::c_char; 128];
        if libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let slave = File::from_raw_fd(check(libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC))?);
        check(libc::ioctl(slave.as_raw_fd(), libc::TIOCSCTTY as _, 0))?;
        let mut t: libc::termios = std::mem::zeroed();
        check(libc::tcgetattr(slave.as_raw_fd(), &mut t))?;
        t.c_iflag |= libc::IUTF8; // sonst löscht die Rücktaste halbe Umlaute
        check(libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &t))?;
        resize(&master, 120, 30);
        Ok((master, slave))
    }
}

fn viewer(s: UnixStream, hub: &Mutex<Hub>, master: &File) -> std::io::Result<()> {
    let (tx, rx) = sync_channel::<Arc<[u8]>>(512);
    {
        let mut h = lock(hub);
        if h.viewers.len() >= MAX_VIEWERS {
            return Ok(());
        }
        let _ = tx.try_send(h.history.as_slice().into());
        h.viewers.push(tx);
    }
    let (mut input, mut out, mut pty) = (s.try_clone()?, s, master.try_clone()?);
    WRITERS.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        while let Ok(d) = rx.recv() {
            if out.write_all(&d).is_err() {
                break;
            }
        }
        let _ = out.shutdown(std::net::Shutdown::Both);
        WRITERS.fetch_sub(1, Ordering::SeqCst);
    });
    std::thread::spawn(move || {
        while let Ok(Some((kind, data))) = read_console_frame(&mut input) {
            match (kind, &data[..]) {
                (CONSOLE_SIZE, &[a, b, c, d]) => resize(&pty, u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d])),
                (CONSOLE_SIZE, _) => {}
                _ if pty.write_all(&data).is_err() => break,
                _ => {}
            }
        }
        let _ = input.shutdown(std::net::Shutdown::Both);
    });
    Ok(())
}

/// Hauptprogramm des Dienstes. Gibt den Rückgabewert des Befehls zurück.
pub fn host(command: &str) -> Result<i32> {
    let (master, slave) = terminal().context("Terminal öffnen")?;
    let hub = Arc::new(Mutex::new(Hub::default()));
    if let Some(dir) = std::env::var_os("RUNTIME_DIRECTORY") {
        let path = PathBuf::from(dir).join(SOCKET);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).with_context(|| format!("{} öffnen", path.display()))?;
        let (hub, master) = (hub.clone(), master.try_clone()?);
        std::thread::spawn(move || {
            for s in listener.incoming() {
                match s {
                    Ok(s) => drop(viewer(s, &hub, &master)),
                    Err(_) => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        });
    }
    let mut child = Command::new("/bin/sh")
        .args(["-c", command])
        .env("TERM", "xterm-256color")
        .env_remove("RUNTIME_DIRECTORY")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave))
        .spawn()
        .context("Befehl starten")?;
    let reader = std::thread::spawn({
        let (hub, mut master) = (hub.clone(), master);
        move || {
            let (mut buf, mut plain, mut text) = ([0u8; 16 * 1024], Plain::default(), vec![]);
            // Fehler (EIO): niemand hat das Terminal mehr offen
            while let Ok(n @ 1..) = master.read(&mut buf) {
                lock(&hub).add(&buf[..n]);
                plain.feed(&buf[..n], &mut text);
                let _ = std::io::stdout().write_all(&text);
                text.clear();
            }
            plain.flush(&mut text);
            let _ = std::io::stdout().write_all(&text);
        }
    });
    let status = child.wait()?;
    // Beim Stoppen dürfen Prozesse des Befehls noch zu Ende speichern; systemd begrenzt die Zeit
    let end = Instant::now() + Duration::from_secs(1);
    while !reader.is_finished() && (STOPPING.load(Ordering::SeqCst) || Instant::now() < end) {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Die letzten Zeilen, etwa der Grund eines Absturzes, sollen noch in den Fenstern ankommen
    lock(&hub).viewers.clear();
    let end = Instant::now() + Duration::from_secs(1);
    while WRITERS.load(Ordering::SeqCst) > 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(match status.signal() {
        _ if STOPPING.load(Ordering::SeqCst) => 0,
        // Diese Signale sind auch für systemd kein Absturz
        Some(libc::SIGTERM | libc::SIGINT | libc::SIGHUP | libc::SIGPIPE) => 0,
        Some(s) => 128 + s,
        None => status.code().unwrap_or(1),
    })
}

// ---------------------------------------------------------------- im Agent

fn may_open(who: &Who, unit: &str) -> bool {
    who.rights.services.allows(unit)
}

/// In einem Dienst, der als root läuft, könnte eine Eingabe root-Rechte geben.
fn may_type(who: &Who, unit: &str, user: &str) -> bool {
    who.rights.commands && may_open(who, unit) && (user != "root" || who.is_root())
}

pub struct Console {
    stream: UnixStream,
    unit: String,
    user: String,
    /// darf Befehle eingeben
    pub input: bool,
}

pub fn open(who: &Who, unit: &str) -> Result<Console, String> {
    if !valid_unit(unit) || !unit.starts_with(PREFIX) {
        return Err("Eine Konsole haben nur Dienste, die RustRack angelegt hat.".into());
    }
    if !may_open(who, unit) {
        return Err("Keine Berechtigung für die Konsole dieses Dienstes.".into());
    }
    let text = std::fs::read_to_string(PathBuf::from("/etc/systemd/system").join(unit)).map_err(|_| "Diesen Dienst gibt es nicht.")?;
    let spec = Spec::from_unit(&text).ok_or("Die Dienst-Datei wurde von Hand geändert.")?;
    const OLD: &str = "Dieser Dienst läuft noch ohne Konsole. Bearbeite ihn einmal unter „Autostart“ und speichere ihn mit „Jetzt neu starten“.";
    if !text.contains(&format!("ExecStart={AGENT_PATH} console ")) {
        return Err(OLD.into());
    }
    let path = PathBuf::from("/run").join(unit.trim_end_matches(".service")).join(SOCKET);
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        let pid: i32 = sys::run("systemctl", &["show", "-p", "MainPID", "--value", "--", unit])?.trim().parse().unwrap_or(0);
        if pid == 0 {
            return Err(NOT_RUNNING.into());
        }
        // Der Ordner gehört dem User des Dienstes. Er könnte dort einen Verweis auf einen fremden Socket hinlegen, an den nur
        // root darf. Deshalb zählt allein, dass am anderen Ende wirklich der Hauptprozess dieses Dienstes sitzt.
        if let Ok(stream) = UnixStream::connect(&path)
            && serve::peer(&stream).is_ok_and(|c| c.pid == pid)
        {
            let input = may_type(who, unit, &spec.user);
            return Ok(Console { stream, unit: unit.into(), user: spec.user, input });
        }
        if Instant::now() > end {
            return Err(OLD.into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Reicht weiter, bis eine Seite aufhört. Entzogene Rechte wirken auch in einer offenen Konsole.
pub fn relay(uid: u32, name: &str, mut client_in: impl Read, client: &UnixStream, c: Console) -> std::io::Result<()> {
    let (mut from, mut to_client) = (c.stream.try_clone()?, client.try_clone()?);
    let unit = c.unit.clone();
    let down = std::thread::spawn(move || {
        let (mut buf, mut checked) = ([0u8; 16 * 1024], Instant::now());
        while let Ok(n @ 1..) = from.read(&mut buf) {
            if checked.elapsed() > Duration::from_secs(1) {
                checked = Instant::now();
                if !accounts::identify(uid).is_some_and(|w| may_open(&w, &unit)) {
                    break;
                }
            }
            if to_client.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        let _ = to_client.shutdown(std::net::Shutdown::Both);
    });
    let mut typed = Typed::default();
    let log = |data: &[u8]| {
        for line in typed.feed(data) {
            crate::audit::log(AuditKind::Service, name, &format!("In die Konsole von {}: {line}", c.unit), None);
        }
    };
    let r = filter(&mut client_in, &c.stream, log, || accounts::identify(uid).is_some_and(|w| may_type(&w, &c.unit, &c.user)));
    let _ = c.stream.shutdown(std::net::Shutdown::Both);
    let _ = down.join();
    r
}

/// Setzt aus den Tasten die abgeschickten Zeilen zusammen, fürs Protokoll.
#[derive(Default)]
struct Typed {
    line: Vec<u8>,
    escape: bool,
}

impl Typed {
    fn feed(&mut self, data: &[u8]) -> Vec<String> {
        let mut out = vec![];
        for &b in data {
            if self.escape {
                // Ende einer Sondertaste. Pfeil hoch holt einen früheren Befehl zurück, den hier niemand kennt
                if b.is_ascii_alphabetic() || b == b'~' {
                    self.escape = false;
                    if matches!(b, b'A' | b'B') && !self.line.ends_with("↑".as_bytes()) {
                        self.line.extend("↑".as_bytes());
                    }
                }
                // Das O oder [ gleich nach Escape gehört noch dazu
                self.escape |= b == b'O';
                continue;
            }
            match b {
                b'\r' | b'\n' => {
                    let l = String::from_utf8_lossy(&std::mem::take(&mut self.line)).trim().to_string();
                    if !l.is_empty() {
                        out.push(l);
                    }
                }
                0x1b => self.escape = true,
                0x7f | 8 => while self.line.pop().is_some_and(|b| b & 0xc0 == 0x80) {},
                // Strg+U löscht die Zeile
                0x15 => self.line.clear(),
                b if b >= b' ' && self.line.len() < 1000 => self.line.push(b),
                _ => {}
            }
        }
        out
    }
}

/// Wer nur zusieht, kann weder tippen noch die Größe ändern.
fn filter(from: &mut impl Read, mut to: impl Write, mut typed: impl FnMut(&[u8]), may: impl Fn() -> bool) -> std::io::Result<()> {
    while let Some((kind, data)) = read_console_frame(from)? {
        if may() {
            if kind == CONSOLE_DATA {
                typed(&data);
            }
            to.write_all(&console_frame(kind, &data))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_journal_gets_plain_lines() {
        let (mut p, mut out) = (Plain::default(), vec![]);
        // Farben, Titel, eine neu gezeichnete Eingabezeile, Umlaute über Blockgrenzen
        for part in ["\x1b[32mgr", "ün\x1b[0m\r\n\x1b]0;Titel\x07> ", "\r\x1b[K[12:00] Bob joined\r\n> \x1b(B", "a\x08b"] {
            p.feed(part.as_bytes(), &mut out);
        }
        p.flush(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "grün\n[12:00] Bob joined\n> b\n");
    }

    #[test]
    fn history_is_bounded_and_slow_viewers_are_dropped() {
        let mut h = Hub::default();
        let (tx, rx) = sync_channel(2);
        h.viewers.push(tx);
        for i in 0..100_000 {
            h.add(format!("Zeile {i}\n").as_bytes());
        }
        assert!(h.history.len() <= 2 * HISTORY && h.history.starts_with(b"Zeile ") && h.history.ends_with(b"Zeile 99999\n"));
        assert!(h.viewers.is_empty());
        assert_eq!(rx.iter().count(), 2);
    }

    #[test]
    fn typed_lines_for_the_log() {
        let mut t = Typed::default();
        assert!(t.feed("say hä".as_bytes()).is_empty());
        assert_eq!(t.feed(b"\x7fallo\r\r"), ["say hallo"]);
        assert_eq!(t.feed(b"weg\x15stop\x1b[D\x1b[C\r"), ["stop"]);
        assert_eq!(t.feed(b"\x1b[A\r\x1bOA\r"), ["↑", "↑"]);
    }

    #[test]
    fn watching_never_types() {
        let input = [console_frame(CONSOLE_DATA, b"stop\r"), console_frame(CONSOLE_SIZE, &[0, 80, 0, 24])].concat();
        let pass = |may: bool| {
            let mut out = vec![];
            filter(&mut &input[..], &mut out, |_| {}, || may).unwrap();
            out
        };
        assert_eq!(pass(true), input);
        assert!(pass(false).is_empty());
    }
}
