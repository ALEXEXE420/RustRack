//! Der Dienst und die Brücke.

use crate::accounts::{self, Who};
use crate::{audit, console, recording, screen, services, sudo, tasks};
use anyhow::{Context, Result};
use rustrack_shared::protocol::{AuditKind, FileAction, MAX_REQUEST_LINE, encode};
use rustrack_shared::rights::Screen;
use rustrack_shared::{AgentInfo, NO_ACCOUNT, Op, PROTOCOL_VERSION, Reply, Request, Response, SOCKET_PATH, Sampler, SignalKind};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Gleichzeitige Aktionen je Verbindung
const MAX_BUSY: usize = 16;
const MAX_CLIENTS: usize = 256;
/// Je Linux-User, damit ein einzelner nicht alle anderen aussperrt
const MAX_PER_USER: usize = 32;
/// Prozentwerte brauchen zwei Messungen: Die zweite kommt schnell, damit die Anzeige nicht mit lauter Nullen beginnt.
const FIRST_GAP: Duration = Duration::from_millis(300);
static CLIENTS: Mutex<Option<HashMap<u32, usize>>> = Mutex::new(None);

/// Ein belegter Platz; er wird frei, sobald die Verbindung endet, auch nach einem Fehler.
struct Seat(u32);

impl Seat {
    fn take(uid: u32) -> Option<Seat> {
        let mut c = CLIENTS.lock().unwrap_or_else(|p| p.into_inner());
        let c = c.get_or_insert_default();
        // root bleibt immer ein Weg hinein
        let full = c.values().sum::<usize>() >= MAX_CLIENTS && uid != 0;
        let mine = c.entry(uid).or_default();
        if full || *mine >= MAX_PER_USER {
            return None;
        }
        *mine += 1;
        Some(Seat(uid))
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut c = CLIENTS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = c.as_mut().and_then(|c| c.get_mut(&self.0)) {
            *n -= 1;
        }
    }
}

pub fn serve() -> Result<()> {
    let path = Path::new(SOCKET_PATH);
    let dir = path.parent().expect("fester Pfad");
    std::fs::create_dir_all(dir).with_context(|| format!("{} anlegen", dir.display()))?;
    if UnixStream::connect(path).is_ok() {
        anyhow::bail!("der Agent läuft schon");
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).with_context(|| format!("{SOCKET_PATH} öffnen"))?;
    // Jeder Linux-User darf sich verbinden; was er darf, entscheidet der Agent je Anfrage.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    eprintln!("RustRack Agent {} bereit auf {SOCKET_PATH}", env!("CARGO_PKG_VERSION"));
    std::thread::spawn(|| {
        // Ein Fehler beim Auswerten darf die Aufzeichnung nicht für immer beenden
        while std::panic::catch_unwind(recording::run).is_err() {
            std::thread::sleep(Duration::from_secs(5));
        }
    });
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Verbindung nicht angenommen: {e}");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let Some(seat) = peer(&stream).ok().and_then(|c| Seat::take(c.uid)) else {
            eprintln!("Verbindung abgelehnt: zu viele gleichzeitig");
            continue;
        };
        std::thread::spawn(move || {
            let _seat = seat;
            if let Err(e) = client(stream) {
                eprintln!("Verbindung beendet: {e:#}");
            }
        });
    }
    Ok(())
}

/// Wer am anderen Ende sitzt, laut Kernel
pub fn peer(s: &UnixStream) -> Result<libc::ucred> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    if r != 0 {
        return Err(std::io::Error::last_os_error()).context("Linux-User der Verbindung lesen");
    }
    Ok(cred)
}

fn os_name() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string())))
        .unwrap_or_else(|| "Linux".into())
}

type Out = Arc<Mutex<UnixStream>>;

fn send(out: &Out, r: &Response) -> std::io::Result<()> {
    out.lock().unwrap_or_else(|p| p.into_inner()).write_all(encode(r).as_bytes())
}

fn client(stream: UnixStream) -> Result<()> {
    let uid = peer(&stream)?.uid;
    // Ein Client, der nicht mehr liest, darf den Thread nicht für immer festhalten
    stream.set_write_timeout(Some(Duration::from_secs(20)))?;
    let out: Out = Arc::new(Mutex::new(stream.try_clone()?));
    let result = requests(uid, &stream, &out);
    // beendet auch den Thread mit den Datenständen
    let _ = stream.shutdown(std::net::Shutdown::Both);
    result
}

fn requests(uid: u32, stream: &UnixStream, out: &Out) -> Result<()> {
    let mut input = BufReader::new(stream.try_clone()?);
    let busy = Arc::new(AtomicUsize::new(0));
    let (mut greeted, mut watching) = (false, false);
    loop {
        let mut line = Vec::new();
        match input.by_ref().take(MAX_REQUEST_LINE as u64).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(_) if line.last() != Some(&b'\n') => anyhow::bail!("Anfrage zu lang oder abgeschnitten"),
            Ok(_) => {}
        }
        let Request { id, op } = match serde_json::from_slice(&line) {
            Ok(r) => r,
            Err(e) => {
                send(out, &Response::Answer { id: 0, result: Err(format!("Unbekannte Anfrage: {e}")) })?;
                continue;
            }
        };
        let answer = |result| send(out, &Response::Answer { id, result });
        let Some(who) = accounts::identify(uid) else {
            answer(Err(NO_ACCOUNT.into()))?;
            continue;
        };
        match op {
            Op::Hello { protocol } => {
                greeted = protocol == PROTOCOL_VERSION;
                answer(Ok(Reply::Hello(Box::new(AgentInfo {
                    version: env!("CARGO_PKG_VERSION").into(),
                    protocol: PROTOCOL_VERSION,
                    hostname: std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().into(),
                    os: os_name(),
                    user: who.name,
                    uid: who.uid,
                    role: who.role,
                    rights: who.rights,
                }))))?;
            }
            _ if !greeted => answer(Err("Client und Agent passen nicht zusammen.".into()))?,
            Op::Watch { interval_ms } => {
                answer(Ok(Reply::Done))?;
                if !std::mem::replace(&mut watching, true) {
                    let out = out.clone();
                    std::thread::spawn(move || watch(uid, &out, Duration::from_millis(interval_ms.clamp(500, 60_000))));
                }
            }
            Op::ScreenOpen => {
                let vnc = if watching { Err("Der Bildschirm braucht eine eigene Verbindung.".into()) } else { screen::connect(&who) };
                audit::log(AuditKind::Login, &who.name, "Bildschirm öffnen", vnc.as_ref().err().map(String::as_str));
                match vnc {
                    Ok(vnc) => {
                        answer(Ok(Reply::Done))?;
                        return Ok(screen::relay(uid, &who.name, input, stream, vnc)?);
                    }
                    Err(e) => answer(Err(e))?,
                }
            }
            Op::ConsoleOpen { unit } => {
                let c = if watching { Err("Eine Konsole braucht eine eigene Verbindung.".into()) } else { console::open(&who, &unit) };
                match c {
                    Ok(c) => {
                        audit::log(AuditKind::Service, &who.name, &format!("Konsole von {unit} öffnen{}", if c.input { "" } else { " (nur ansehen)" }), None);
                        answer(Ok(Reply::Console { input: c.input }))?;
                        return Ok(console::relay(uid, &who.name, input, stream, c)?);
                    }
                    Err(e) => answer(Err(e))?,
                }
            }
            // Alles andere kann dauern und läuft daneben, damit Anzeige und weitere Anfragen nicht warten
            op => {
                if busy.fetch_add(1, Ordering::SeqCst) >= MAX_BUSY {
                    busy.fetch_sub(1, Ordering::SeqCst);
                    answer(Err("Zu viele Anfragen gleichzeitig.".into()))?;
                    continue;
                }
                let (out, busy) = (out.clone(), busy.clone());
                std::thread::spawn(move || {
                    let result = handle(&who, op);
                    let _ = send(&out, &Response::Answer { id, result });
                    busy.fetch_sub(1, Ordering::SeqCst);
                });
            }
        }
    }
}

fn watch(uid: u32, out: &Out, every: Duration) {
    let mut sampler = Sampler::default();
    let mut gap = FIRST_GAP;
    while accounts::identify(uid).is_some() && send(out, &Response::Snapshot(Box::new(sampler.sample(&tasks::collect())))).is_ok() {
        std::thread::sleep(std::mem::replace(&mut gap, every));
    }
    let _ = out.lock().unwrap_or_else(|p| p.into_inner()).shutdown(std::net::Shutdown::Both);
}

/// Prüft die Rechte und führt aus. Alles, was etwas verändert, kommt mit Ergebnis ins Protokoll.
fn handle(who: &Who, op: Op) -> Result<Reply, String> {
    let admin = || if who.rights.accounts { Ok(()) } else { Err("Das darf nur ein Admin.".to_string()) };
    let done = |r: Result<(), String>| r.map(|()| Reply::Done);
    let root = || if who.is_root() { Ok(()) } else { Err("Das Protokoll sieht nur root.".to_string()) };
    let kind = match &op {
        Op::Signal { .. } | Op::ServiceAction { .. } | Op::SaveService { .. } | Op::DeleteService { .. } | Op::ScreenPower { .. } => AuditKind::Service,
        Op::SudoRun { .. } => AuditKind::Service,
        _ => AuditKind::Other,
    };
    let (action, result) = match op {
        Op::Services => return services::list().map(Reply::Services),
        Op::Logs { unit } => return services::logs(who, &unit).map(Reply::Text),
        Op::ServiceSpec { unit } => return services::spec(who, &unit).map(Reply::Spec),
        Op::SudoFiles => return Ok(Reply::Files(sudo::list(&who.rights))),
        Op::ScreenStatus => return Ok(Reply::Screen(screen::status())),
        Op::Accounts => return admin().and_then(|()| accounts::list()).map(Reply::Accounts),
        Op::Audit => return root().map(|()| Reply::Audit(audit::recent(None, ""))),
        Op::AuditSearch { kind, search } => return root().map(|()| Reply::Audit(audit::recent(kind, &search))),
        Op::Recording => return root().map(|()| Reply::Recording(recording::status())),
        Op::SetRecording { on } => {
            let r = if who.is_root() { recording::set(on) } else { Err("Die Aufzeichnung steuert nur root.".into()) };
            (format!("Aufzeichnung {}", if on { "einschalten" } else { "ausschalten" }), done(r))
        }
        Op::Report(r) => {
            if !who.rights.files {
                return Err("Dieser Account hat kein Recht auf Dateien.".into());
            }
            // Schreibt der Server selbst mit, stünde es sonst doppelt da. Gescheitertes sieht nur der Client, und Kopieren und Entpacken
            // wären sonst nur als langer Befehl zu erkennen.
            if !recording::active() || r.error.is_some() || matches!(r.action, FileAction::Copy | FileAction::Extract) {
                audit::log(AuditKind::File, &who.name, &r.text(), r.error.as_deref());
            }
            return Ok(Reply::Done);
        }
        Op::Signal { pid, start, signal } => {
            let how = if signal == SignalKind::Kill { " (sofort)" } else { "" };
            // Der Name muss vor dem Beenden gelesen werden
            let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            (format!("Prozess {} ({pid}) beenden{how}", name.trim()), if name.trim() == "auditd" && !who.is_root() {
                Err("Die Aufzeichnung steuert nur root.".into())
            } else {
                done(tasks::signal(&who.rights, pid, start, signal))
            })
        }
        Op::ServiceAction { unit, action } => (format!("Dienst {unit} {}", action.label()), done(services::act(who, &unit, action))),
        Op::SaveService { spec } => {
            let text = format!("Dienst {} speichern (User {}): {}", spec.name, spec.user, spec.command);
            (text, done(services::save(who, &spec)))
        }
        Op::DeleteService { unit } => (format!("Dienst {unit} löschen"), done(services::delete(who, &unit))),
        Op::SaveAccount { account, password } => {
            let locked = if account.locked { ", gesperrt" } else { "" };
            let pass = if password.is_some() { ", neues Passwort" } else { "" };
            let text = format!("Account {} speichern ({}{locked}{pass})", account.name, account.role.label());
            (text, done(admin().and_then(|()| accounts::save_account(who, account, password))))
        }
        Op::DeleteAccount { name, with_user } => {
            let extra = if with_user { " samt Linux-User" } else { "" };
            (format!("Account {name} löschen{extra}"), done(admin().and_then(|()| accounts::delete(who, &name, with_user))))
        }
        Op::SudoRun { path } => (format!("mit sudo ausführen: {path}"), sudo::run(&who.rights, &path).map(Reply::Text)),
        Op::ScreenSetup => ("Bildschirm einrichten".into(), done(admin().and_then(|()| screen::setup()))),
        Op::ScreenPower { on } => {
            let r = if who.rights.screen == Screen::Control { screen::power(on) } else { Err("Keine Berechtigung, den Bildschirm zu steuern.".into()) };
            (format!("Bildschirm {}", if on { "starten" } else { "beenden" }), done(r))
        }
        Op::Hello { .. } | Op::Watch { .. } | Op::ScreenOpen | Op::ConsoleOpen { .. } => return Err("Unbekannte Anfrage".into()),
    };
    audit::log(kind, &who.name, &action, result.as_ref().err().map(String::as_str));
    result
}

pub fn bridge() -> Result<()> {
    let sock = UnixStream::connect(SOCKET_PATH).with_context(|| format!("RustRack Agent nicht erreichbar ({SOCKET_PATH})"))?;
    let mut up = sock.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut up);
        let _ = up.shutdown(std::net::Shutdown::Write);
    });
    let (mut r, mut w) = (sock, std::io::stdout().lock());
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        w.write_all(&buf[..n])?;
        w.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_user_cannot_take_every_seat() {
        let mut mine: Vec<Seat> = (0..MAX_PER_USER).map(|_| Seat::take(4242).unwrap()).collect();
        assert!(Seat::take(4242).is_none() && Seat::take(4243).is_some());
        mine.pop();
        assert!(Seat::take(4242).is_some(), "ein freier Platz ist wieder nutzbar");
    }
}
