//! Bildschirm: ein gemeinsamer Desktop als eigener Linux-User ohne Login. Der VNC-Server hat keinen Netzwerk-Port, nur einen
//! Socket, an den außer ihm nur root kommt. Wer nur zusehen darf, dessen Tastatur und Maus filtert der Agent heraus.

use crate::accounts::{self, Who};
use crate::{serve, sys, tasks};
use rustrack_shared::AGENT_PATH;
use rustrack_shared::protocol::ScreenStatus;
use rustrack_shared::rights::Screen;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const USER: &str = "rustrack-desktop";
const UNIT: &str = "rustrack-desktop.service";
const UNIT_FILE: &str = "/etc/systemd/system/rustrack-desktop.service";
const DIR: &str = "/run/rustrack-desktop";
const SOCKET: &str = "/run/rustrack-desktop/vnc.sock";
const DISPLAY: &str = ":90";

pub fn status() -> ScreenStatus {
    ScreenStatus {
        installed: sys::installed("Xvnc") && Path::new(UNIT_FILE).exists(),
        running: sys::run("systemctl", &["is-active", "--quiet", UNIT]).is_ok(),
    }
}

pub fn setup() -> Result<(), String> {
    if !["Xvnc", "openbox", "xterm"].into_iter().all(sys::installed) {
        sys::install(
            &["tigervnc-standalone-server", "openbox", "xterm", "xfonts-base", "fonts-dejavu-core"],
            &["tigervnc-server-minimal", "openbox", "xterm", "dejavu-sans-mono-fonts"],
            &["tigervnc", "openbox", "xterm", "ttf-dejavu"],
        )?;
    }
    if sys::run("id", &["-u", USER]).is_err() {
        sys::run("useradd", &["-r", "-m", "-d", "/var/lib/rustrack-desktop", "-s", "/usr/sbin/nologin", USER])?;
    }
    let unit = format!(
        "[Unit]\nDescription=RustRack Bildschirm\n\n\
         [Service]\nUser={USER}\nWorkingDirectory=~\nRuntimeDirectory=rustrack-desktop\nRuntimeDirectoryMode=0700\n\
         ExecStart={AGENT_PATH} desktop\nRestart=on-failure\nRestartSec=3\n\n\
         [Install]\nWantedBy=multi-user.target\n"
    );
    std::fs::write(UNIT_FILE, unit).map_err(|e| e.to_string())?;
    sys::run("systemctl", &["daemon-reload"]).map(drop)
}

pub fn power(on: bool) -> Result<(), String> {
    sys::run("systemctl", &[if on { "start" } else { "stop" }, UNIT])?;
    let end = Instant::now() + Duration::from_secs(15);
    while on && UnixStream::connect(SOCKET).is_err() {
        if Instant::now() > end {
            return Err(format!("Der Bildschirm startet nicht. Details: journalctl -u {UNIT}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub fn connect(who: &Who) -> Result<UnixStream, String> {
    if who.rights.screen == Screen::None {
        return Err("Keine Berechtigung für den Bildschirm.".into());
    }
    let vnc = UnixStream::connect(SOCKET).map_err(|_| "Der Bildschirm läuft nicht.")?;
    // Der Ordner gehört dem User des Bildschirms. Er könnte dort einen Verweis auf einen fremden Socket hinlegen, an den nur
    // root darf. Deshalb zählt allein, dass am anderen Ende wirklich dieser User sitzt.
    let owner = serve::peer(&vnc).ok().and_then(|c| tasks::users().remove(&c.uid));
    if owner.as_deref() != Some(USER) {
        return Err("Am Bildschirm-Socket antwortet ein fremdes Programm. Die Verbindung wurde abgelehnt.".into());
    }
    Ok(vnc)
}

/// Wer den Bildschirm gerade steuert: Was dort läuft, gehört für Linux allein dem User rustrack-desktop.
static CONTROL: Mutex<Vec<String>> = Mutex::new(vec![]);

pub fn controllers() -> Vec<String> {
    let mut all = CONTROL.lock().unwrap_or_else(|p| p.into_inner()).clone();
    all.sort();
    all.dedup();
    all
}

pub fn uid() -> Option<u32> {
    crate::tasks::users().into_iter().find(|u| u.1 == USER).map(|u| u.0)
}

/// Reicht RFB weiter, bis eine Seite aufhört.
pub fn relay(uid: u32, name: &str, client_in: impl Read, client: &UnixStream, vnc: UnixStream) -> std::io::Result<()> {
    let steers = accounts::identify(uid).is_some_and(|w| w.rights.screen == Screen::Control);
    let list = || CONTROL.lock().unwrap_or_else(|p| p.into_inner());
    if steers {
        list().push(name.into());
    }
    let r = pass_on(uid, client_in, client, vnc);
    if steers {
        let mut l = list();
        if let Some(i) = l.iter().position(|n| n == name) {
            l.remove(i);
        }
    }
    r
}

fn pass_on(uid: u32, mut client_in: impl Read, client: &UnixStream, vnc: UnixStream) -> std::io::Result<()> {
    let (mut from_vnc, mut to_client) = (vnc.try_clone()?, client.try_clone()?);
    let down = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_vnc, &mut to_client);
        let _ = to_client.shutdown(std::net::Shutdown::Both);
    });
    let r = filter(&mut client_in, &vnc, || accounts::identify(uid).map_or(Screen::None, |w| w.rights.screen));
    let _ = vnc.shutdown(std::net::Shutdown::Both);
    let _ = down.join();
    r
}

/// Liest die Nachrichten des Clients einzeln und lässt nur durch, was er darf. Die Rechte werden jedes Mal neu geprüft.
fn filter(from: &mut impl Read, mut to: impl Write, access: impl Fn() -> Screen) -> std::io::Result<()> {
    let bad = || std::io::Error::other("unbekannte Bildschirm-Nachricht");
    // Version, Sicherheitstyp, gemeinsam nutzen: einzeln weitergeben, denn der Server antwortet auf jeden Schritt
    for len in [12, 1, 1] {
        let mut hello = vec![0; len];
        from.read_exact(&mut hello)?;
        to.write_all(&hello)?;
    }
    loop {
        let mut kind = [0];
        if from.read(&mut kind)? == 0 {
            return Ok(());
        }
        // Länge nach dem ersten Byte; ob es eine Eingabe ist
        let (head, input) = match kind[0] {
            0 => (19, false),
            2 => (3, false),
            3 => (9, false),
            4 | 6 => (7, true),
            5 => (5, true),
            _ => return Err(bad()),
        };
        let mut msg = vec![kind[0]];
        msg.resize(1 + head, 0);
        from.read_exact(&mut msg[1..])?;
        let rest = match kind[0] {
            2 => 4 * usize::from(u16::from_be_bytes([msg[2], msg[3]])),
            6 => u32::from_be_bytes([msg[4], msg[5], msg[6], msg[7]]) as usize,
            _ => 0,
        };
        if rest > 1024 * 1024 {
            return Err(bad());
        }
        msg.resize(1 + head + rest, 0);
        from.read_exact(&mut msg[1 + head..])?;
        match access() {
            Screen::None => return Ok(()),
            Screen::View if input => {}
            _ => to.write_all(&msg)?,
        }
    }
}

/// Läuft als User rustrack-desktop: startet VNC-Server, Fensterverwaltung und ein Terminal.
pub fn desktop() -> anyhow::Result<()> {
    let auth = format!("{DIR}/xauth");
    let mut cookie = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut cookie)?;
    // Xauthority-Eintrag, der für jeden Rechnernamen gilt. Ohne ihn käme jeder lokale User an diese Anzeige.
    let mut entry = vec![0xff, 0xff, 0, 0];
    for part in [&DISPLAY.as_bytes()[1..], b"MIT-MAGIC-COOKIE-1", &cookie] {
        entry.extend((part.len() as u16).to_be_bytes());
        entry.extend(part);
    }
    let _ = std::fs::remove_file(&auth);
    std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&auth)?.write_all(&entry)?;
    let mut x = Command::new("Xvnc")
        .args([DISPLAY, "-auth", &auth, "-geometry", "1280x800", "-depth", "24", "-nolisten", "tcp", "-SecurityTypes", "None"])
        .args(["-AlwaysShared", "-rfbport=-1", &format!("-rfbunixpath={SOCKET}"), "-rfbunixmode=0600", "-desktop", "RustRack"])
        .stdin(Stdio::null())
        .spawn()?;
    let end = Instant::now() + Duration::from_secs(15);
    while UnixStream::connect(SOCKET).is_err() {
        if x.try_wait()?.is_some() || Instant::now() > end {
            anyhow::bail!("Xvnc ist nicht gestartet");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for (program, args) in [("openbox", &[][..]), ("xterm", &["-geometry", "100x30+40+40", "-fa", "DejaVu Sans Mono", "-fs", "11"])] {
        let mut c = Command::new(program)
            .args(args)
            .env("DISPLAY", DISPLAY)
            .env("XAUTHORITY", &auth)
            .env("SHELL", "/bin/bash")
            .stdin(Stdio::null())
            .spawn()?;
        std::thread::spawn(move || c.wait());
    }
    let status = x.wait()?;
    anyhow::bail!("Xvnc beendet: {status}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(access: Screen, msgs: &[&[u8]]) -> Vec<u8> {
        let input = [&[b'h'; 14][..], &msgs.concat()].concat();
        let mut out = vec![];
        filter(&mut &input[..], &mut out, || access).unwrap();
        out.split_off(14)
    }

    #[test]
    fn each_step_of_the_greeting_passes_at_once() {
        let mut out = vec![];
        assert!(filter(&mut &[b'h'; 12][..], &mut out, || Screen::View).is_err(), "danach fehlt der Rest");
        assert_eq!(out.len(), 12);
    }

    #[test]
    fn viewers_cannot_type_or_click() {
        let update: &[u8] = &[3, 1, 0, 0, 0, 0, 5, 0, 3, 32];
        let enc: &[u8] = &[2, 0, 0, 1, 0, 0, 0, 0];
        let (key, mouse): (&[u8], &[u8]) = (&[4, 1, 0, 0, 0, 0, 0, 65], &[5, 1, 0, 9, 0, 9]);
        let paste: &[u8] = &[6, 0, 0, 0, 0, 0, 0, 2, b'r', b'm'];
        let all = [enc, key, update, mouse, paste, update];
        assert_eq!(pass(Screen::Control, &all), all.concat());
        assert_eq!(pass(Screen::View, &all), [enc, update, update].concat());
        assert_eq!(pass(Screen::None, &all), b"");
        assert!(filter(&mut &[&[0; 14][..], &[99, 1, 2]].concat()[..], vec![], || Screen::Control).is_err());
    }
}
