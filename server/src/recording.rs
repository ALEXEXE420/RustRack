//! Aufzeichnung: lässt den Linux-Kernel (auditd) mitschreiben, was angemeldete User tun, auch am Agent vorbei, und überträgt es ins
//! Protokoll. Nur root schaltet sie ein und aus. An den Einstellungen von SSH ändert sie nichts.

use crate::trail::{self, SHARES, System, Trail};
use crate::{audit, screen, sys, tasks};
use rustrack_shared::protocol::{AuditEntry, AuditKind, Recording};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const STATE: &str = "/var/lib/rustrack/recording.json";
const RULES: &str = "/etc/audit/rules.d/70-rustrack.rules";
const LOG: &str = "/var/log/audit/audit.log";
const KEYS: [&str; 5] = ["rustrack-cmd", "rustrack-file", "rustrack-write", "rustrack-read", "rustrack-kill"];
/// So viel wird auf einmal gelesen.
const CHUNK: u64 = 8 << 20;
const CHECK_EVERY: Duration = Duration::from_secs(60);

/// Läuft gerade und liefert: Dann zählt nur, was der Server selbst sieht, nicht was ein Client meldet.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static PROBLEM: Mutex<Option<String>> = Mutex::new(None);
/// Schützt Regeln und Stand vor gleichzeitigen Änderungen
static CHANGE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    on: bool,
    /// Bis hierher ist die Datei ausgewertet.
    inode: u64,
    offset: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn load() -> State {
    std::fs::read(STATE).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save(s: &State) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        let tmp = format!("{STATE}.neu");
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
        std::io::Write::write_all(&mut f, &serde_json::to_vec(s)?)?;
        std::fs::rename(tmp, STATE)
    };
    write().map_err(|e| format!("Aufzeichnung nicht gespeichert: {e}"))
}

pub fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

pub fn status() -> Recording {
    Recording { on: load().on, problem: lock(&PROBLEM).clone() }
}

/// sftp-server der gängigen Distributionen
const SFTP: [&str; 4] = ["/usr/lib/openssh/sftp-server", "/usr/libexec/openssh/sftp-server", "/usr/lib/ssh/sftp-server", "/usr/libexec/sftp-server"];
const SSHD: [&str; 5] = ["/usr/lib/openssh/sshd-session", "/usr/libexec/openssh/sshd-session", "/usr/lib/ssh/sshd-session", "/usr/libexec/sshd-session", "/usr/sbin/sshd"];

/// sshd kann SFTP auch selbst erledigen, dann gibt es kein eigenes Programm dafür.
fn internal_sftp() -> bool {
    let extra = std::fs::read_dir("/etc/ssh/sshd_config.d").into_iter().flatten().flatten().map(|e| e.path());
    extra.chain([PathBuf::from("/etc/ssh/sshd_config")]).any(|p| {
        std::fs::read_to_string(p).is_ok_and(|t| t.lines().any(|l| !l.trim_start().starts_with('#') && l.contains("internal-sftp")))
    })
}

/// Die Regeln, je eine Zeile für auditctl. `there`: Gibt es dieses Programm?
fn rules(arch: &str, desktop: Option<u32>, internal: bool, there: impl Fn(&str) -> bool) -> Vec<String> {
    // ARM64 kennt nur die neueren Aufrufe
    let (arches, files, open): (&[&str], _, _) = if arch == "aarch64" {
        (&["b64"], "unlinkat,renameat,renameat2,linkat,mkdirat,truncate", false)
    } else {
        (&["b64", "b32"], "unlink,unlinkat,rmdir,rename,renameat,renameat2,link,linkat,mkdir,mkdirat,truncate", true)
    };
    let mut out = vec![];
    // Alles, was zu einer Anmeldung gehört, auch nach sudo und su; dazu der Bildschirm, der keine Anmeldung hat
    let mut people = vec!["-F auid!=unset".to_string()];
    people.extend(desktop.map(|uid| format!("-F uid={uid} -F auid=unset")));
    for a in arches {
        let mut add = |calls: &str, filter: &str, key: &str| out.push(format!("-a always,exit -F arch={a} -S {calls} {filter} -F success=1 -F key=rustrack-{key}"));
        for who in &people {
            add("execve,execveat", who, "cmd");
            add(files, who, "file");
            add("openat", &format!("-F a2&3 {who}"), "write");
            add("openat2", who, "write");
            if open {
                add("open", &format!("-F a1&3 {who}"), "write");
                add("creat", who, "write");
            }
            add("kill,tkill,tgkill,pidfd_send_signal", &format!("-F a1!=0 {who}"), "kill");
        }
        // Lesen nur bei Programmen, die Dateien weitergeben: Das sind die Downloads
        let read = if open { "open,openat" } else { "openat" };
        for exe in SFTP.iter().chain(SSHD.iter().filter(|_| internal)).filter(|p| there(p)) {
            add(read, &format!("-F exe={exe} -F auid!=unset"), "read");
        }
        for (exe, _) in SHARES.iter().filter(|s| there(s.0)) {
            add(read, &format!("-F exe={exe} -F auid=unset -F euid!=0"), "read");
            add("openat2", &format!("-F exe={exe} -F auid=unset -F euid!=0"), "read");
            add(files, &format!("-F exe={exe} -F auid=unset -F euid!=0"), "file");
        }
    }
    out
}

fn wanted() -> Vec<String> {
    rules(std::env::consts::ARCH, screen::uid(), internal_sftp(), |p| std::fs::canonicalize(p).is_ok_and(|c| c == Path::new(p)))
}

fn auditctl(args: &[&str]) -> Result<String, String> {
    sys::run("auditctl", args)
}

fn remove_rules() {
    for k in KEYS {
        let _ = auditctl(&["-D", "-k", k]);
    }
}

fn number(status: &str, key: &str) -> Option<u64> {
    status.lines().find_map(|l| l.strip_prefix(key)?.trim().parse().ok())
}

/// Setzt alle Regeln neu. Eine Regel, die dieser Kernel nicht kennt, hält die anderen nicht auf; ohne die wichtigen ist es ein Fehler.
fn apply(rules: &[String]) -> Result<(), String> {
    let s = auditctl(&["-s"])?;
    if number(&s, "enabled") == Some(2) {
        return Err("Die Überwachungsregeln dieses Servers sind gesperrt. Das ändert nur ein Neustart ohne diese Sperre.".into());
    }
    remove_rules();
    // Manche Distributionen schalten die Überwachung mit dieser Regel ganz ab
    if auditctl(&["-l"])?.contains("never,task") {
        auditctl(&["-d", "never,task"])?;
    }
    tune();
    let mut kept = vec!["## Von RustRack (Accounts → Protokoll). Änderungen werden überschrieben.".to_string(), "-b 32768".into(), "--backlog_wait_time 100".into()];
    for r in rules {
        match auditctl(&r.split(' ').collect::<Vec<_>>()) {
            Ok(_) => kept.push(r.clone()),
            // 32-Bit-Aufrufe und neuere Aufrufe fehlen manchem Kernel oder auditctl
            Err(e) if r.contains("arch=b32") || r.contains("openat2") => eprintln!("Regel ausgelassen: {r}: {e}"),
            Err(e) => {
                remove_rules();
                return Err(format!("Die Aufzeichnung geht auf diesem Server nicht: {e}"));
            }
        }
    }
    auditctl(&["-e", "1"])?;
    std::fs::write(RULES, kept.join("\n") + "\n").map_err(|e| format!("{RULES}: {e}"))
}

/// Fehlt etwas? Dann der Grund.
fn missing() -> Option<String> {
    let s = match auditctl(&["-s"]) {
        Ok(s) => s,
        Err(e) => return Some(e),
    };
    if number(&s, "enabled").unwrap_or(0) == 0 {
        return Some("Die Überwachung im Kernel ist abgeschaltet.".into());
    }
    if number(&s, "pid").unwrap_or(0) == 0 {
        return Some("Der Dienst auditd läuft nicht.".into());
    }
    let list = auditctl(&["-l"]).unwrap_or_default();
    if list.contains("never,task") || KEYS.iter().any(|k| *k != "rustrack-read" && !list.contains(k)) {
        return Some("Die Regeln der Aufzeichnung fehlen.".into());
    }
    None
}

/// Lieber fehlt bei Überlast ein Eintrag, als dass Programme auf dem Server warten. Beim Start des Servers setzt die Vorgabe der
/// Distribution das zurück.
fn tune() {
    if auditctl(&["-s"]).is_ok_and(|s| number(&s, "backlog_wait_time") != Some(100) || number(&s, "backlog_limit").unwrap_or(0) < 32768) {
        let _ = auditctl(&["-b", "32768"]);
        let _ = auditctl(&["--backlog_wait_time", "100"]);
    }
}

fn start_auditd() -> Result<(), String> {
    // auditd nimmt oft keinen „restart“ an, „start“ geht immer
    sys::run("systemctl", &["enable", "--now", "auditd.service"]).map(drop)
}

fn turn_on() -> Result<(), String> {
    // In einem Container gehört das Überwachungssystem dem Rechner darunter
    if let Ok(c) = sys::run("systemd-detect-virt", &["--container"]) {
        return Err(format!("Die Aufzeichnung geht hier nicht: Dieser Server ist ein Container ({}), und der darf den Kernel nicht überwachen.", c.trim()));
    }
    if !sys::installed("auditctl") || !sys::installed("auditd") {
        sys::install(&["auditd"], &["audit"], &["audit"])?;
    }
    start_auditd()?;
    apply(&wanted())?;
    let end = Instant::now() + Duration::from_secs(5);
    while let Some(why) = missing() {
        if Instant::now() > end {
            remove_rules();
            let _ = std::fs::remove_file(RULES);
            return Err(format!("Die Aufzeichnung geht auf diesem Server nicht: {why}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let m = std::fs::metadata(LOG).map_err(|e| format!("{LOG}: {e}"))?;
    save(&State { on: true, inode: m.ino(), offset: m.len() })
}

pub fn set(on: bool) -> Result<(), String> {
    let _g = lock(&CHANGE);
    if on == load().on {
        return Ok(());
    }
    if on {
        turn_on()?;
    } else {
        remove_rules();
        match std::fs::remove_file(RULES) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{RULES}: {e}")),
            _ => {}
        }
        save(&State::default())?;
    }
    *lock(&PROBLEM) = None;
    ACTIVE.store(on, Ordering::SeqCst);
    Ok(())
}

struct Server {
    users: HashMap<u32, String>,
    screen: Option<(u32, Vec<String>)>,
}

impl System for Server {
    fn user(&self, uid: u32) -> Option<String> {
        self.users.get(&uid).cloned()
    }
    fn known_name(&self, name: &str) -> bool {
        self.users.values().any(|u| u == name)
    }
    fn root_of(&self, pid: u32) -> String {
        std::fs::read_link(format!("/proc/{pid}/root")).ok().and_then(|p| p.to_str().map(|p| p.trim_end_matches('/').to_string())).unwrap_or_default()
    }
    fn screen(&self) -> Option<(u32, Vec<String>)> {
        self.screen.clone()
    }
}

/// Sucht die Datei mit dieser Nummer: Beim Umbrechen wird aus audit.log audit.log.1, dann .2 …
fn find(dir_log: &str, inode: u64) -> Option<(PathBuf, u32)> {
    (0..100).map(|n| (if n == 0 { PathBuf::from(dir_log) } else { PathBuf::from(format!("{dir_log}.{n}")) }, n)).find(|(p, _)| std::fs::metadata(p).is_ok_and(|m| m.ino() == inode))
}

/// Bis wohin die Ereignisse in `text` vollständig sind: Zeilen verschiedener Ereignisse können sich mischen, deshalb wartet alles ab
/// dem ersten, das jünger als eine Sekunde ist. `still`: Es kommt nichts mehr nach. `full`: Das Stück ist so groß wie erlaubt.
fn complete(text: &str, still: bool, full: bool) -> usize {
    let end = text.rfind('\n').map_or(0, |i| i + 1);
    if still {
        return end;
    }
    let time = |l: &str| trail::head(l).map(|h| h.1);
    let newest = text[..end].lines().filter_map(time).fold(0., f64::max);
    let mut at = 0;
    for l in text[..end].split_inclusive('\n') {
        if time(l).is_some_and(|t| t > newest - 1.) {
            // Ein ganzes Stück aus weniger als einer Sekunde: weiterlesen, sonst ginge es hier nie voran
            return if at == 0 && full { end } else { at };
        }
        at += l.len();
    }
    at
}

fn note(action: &str, error: Option<String>) {
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    audit::write(&[AuditEntry { time, user: "RustRack Agent".into(), action: action.into(), error, via: String::new(), kind: AuditKind::Other }]);
}

/// Läuft im Agent, solange es ihn gibt.
pub fn run() {
    let (mut trail, mut read, mut checked, mut lost, mut size) = (Trail::default(), None::<State>, None::<Instant>, None::<u64>, 0);
    let mut saved = Instant::now();
    // Nach einem Neustart wird ab dem letzten festen Stand noch einmal gelesen: Was davon schon im Protokoll steht, nicht wieder eintragen
    let seen: Vec<AuditEntry> = [AuditKind::Other, AuditKind::File, AuditKind::Service, AuditKind::Login, AuditKind::Command].into_iter().flat_map(|k| audit::recent(Some(k), "")).collect();
    let mut behind = false;
    loop {
        // Gibt es noch mehr zu lesen, gleich weiter
        std::thread::sleep(Duration::from_millis(if behind { 20 } else { 1000 }));
        let state = load();
        if !state.on {
            if read.take().is_some() {
                audit::write(&trail.take(None, false));
                trail = Trail::default();
            }
            ACTIVE.store(false, Ordering::SeqCst);
            checked = None;
            continue;
        }
        if checked.is_none_or(|c| c.elapsed() > CHECK_EVERY) {
            check(&mut lost);
            checked = Some(Instant::now());
        }
        let server = Server { users: tasks::users(), screen: screen::uid().map(|u| (u, screen::controllers())) };
        let mut pos = match read.take() {
            Some(p) => p,
            None => {
                recall(LOG, &state, &mut trail, &server);
                state
            }
        };
        let before = pos.clone();
        let still = step(LOG, &mut pos, &mut size, &mut trail, &server);
        behind = !still && pos != before;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0., |d| d.as_secs_f64());
        // Beim Aufholen nach einer Pause gehören die Zeiten zu den Ereignissen, nicht zur Uhr
        let mut ready = if still { trail.take(Some(now), false) } else { vec![] };
        if !trail.idle() && saved.elapsed() > Duration::from_secs(60) {
            ready.extend(trail.take(Some(now), true));
        }
        ready.retain(|e| !seen.contains(e));
        audit::write(&ready);
        // Hat jemand an den Regeln gedreht? Dann gleich nachsehen
        if ready.iter().any(|e| e.kind == AuditKind::Other) {
            checked = None;
        }
        if trail.idle() {
            saved = Instant::now();
            let _g = lock(&CHANGE);
            // Inzwischen ausgeschaltet? Dann nicht wieder einschalten
            let old = load();
            if old.on && old != pos && let Err(e) = save(&pos) {
                eprintln!("{e}");
            }
        }
        read = Some(pos);
    }
}

/// Nach einem Neustart des Agents: aus dem schon ausgewerteten Teil lernen, wer angemeldet ist, ohne es noch einmal einzutragen.
fn recall(log: &str, pos: &State, trail: &mut Trail, server: &dyn System) {
    let Some((path, _)) = find(log, pos.inode) else { return };
    let from = pos.offset.saturating_sub(CHUNK);
    let mut buf = vec![];
    let read = std::fs::File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(from))?;
        f.take(pos.offset - from).read_to_end(&mut buf)
    });
    if read.is_ok() {
        trail.feed(String::from_utf8_lossy(&buf).lines(), server);
        trail.take(None, false);
    }
}

/// Liest ein Stück weiter. Wahr, wenn alles bis zum Ende gelesen ist.
fn step(log: &str, pos: &mut State, size: &mut u64, trail: &mut Trail, server: &dyn System) -> bool {
    let Some((path, n)) = find(log, pos.inode) else {
        let Ok(m) = std::fs::metadata(log) else { return true };
        if pos.inode != 0 {
            note("Aufzeichnung lesen", Some("Ein Teil der Aufzeichnung fehlt: Die Datei wurde gelöscht oder ist zu schnell gewachsen.".into()));
        }
        (pos.inode, pos.offset, *size) = (m.ino(), 0, 0);
        return false;
    };
    let mut buf = vec![];
    let got = std::fs::File::open(&path).and_then(|mut f| {
        let len = f.metadata()?.len();
        if len < pos.offset {
            pos.offset = 0;
        }
        f.seek(SeekFrom::Start(pos.offset))?;
        f.take(CHUNK).read_to_end(&mut buf)?;
        Ok(len)
    });
    let Ok(len) = got else { return true };
    let whole = pos.offset + buf.len() as u64 == len;
    // Seit dem letzten Mal nichts dazugekommen, oder die Datei ist schon abgelegt
    let still = whole && (len == *size || n > 0);
    *size = len;
    let bytes = buf.len();
    let text = String::from_utf8_lossy(&buf);
    // Bei kaputten Zeichen stimmen die Längen nicht mehr: Dann zählt das ganze Stück
    let end = if text.len() == bytes { complete(&text, still, bytes as u64 == CHUNK) } else { text.len() };
    trail.feed(text[..end].lines(), server);
    pos.offset += if text.len() == bytes { end as u64 } else { bytes as u64 };
    if n > 0 && still {
        // weiter mit der nächstjüngeren Datei
        let next = if n == 1 { log.to_string() } else { format!("{log}.{}", n - 1) };
        if let Ok(m) = std::fs::metadata(next) {
            (pos.inode, pos.offset, *size) = (m.ino(), 0, 0);
        }
        return false;
    }
    whole
}

/// Hat jemand die Aufzeichnung am Agent vorbei angehalten? Wieder einschalten und beides festhalten.
fn check(lost: &mut Option<u64>) {
    let _g = lock(&CHANGE);
    if !load().on {
        return;
    }
    tune();
    let rules = wanted();
    let current = std::fs::read_to_string(RULES).unwrap_or_default();
    let why = missing();
    // Neu installiert (FTP, Bildschirm) oder weggefallen: Regeln anpassen, ohne Meldung
    let outdated = rules.iter().any(|r| !r.contains("b32") && !r.contains("openat2") && !current.contains(r.as_str()));
    let mut problem = None;
    if why.is_some() || outdated {
        let _ = start_auditd();
        problem = apply(&rules).err().or_else(missing);
    }
    if let Some(why) = why {
        let before = lock(&PROBLEM).is_some();
        match &problem {
            None => note("Aufzeichnung wieder einschalten", Some(why)),
            Some(p) if !before => note("Aufzeichnung wieder einschalten", Some(format!("Es fehlen Einträge. {p}"))),
            _ => {}
        }
    }
    ACTIVE.store(problem.is_none(), Ordering::SeqCst);
    *lock(&PROBLEM) = problem;
    if let Some(n) = auditctl(&["-s"]).ok().and_then(|s| number(&s, "lost")) {
        if lost.is_some_and(|old| n > old) {
            note("Aufzeichnung", Some(format!("{} Ereignisse gingen verloren, weil zu viele auf einmal kamen.", n - lost.unwrap_or(0))));
        }
        *lost = Some(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_cover_everyone_who_logged_in() {
        let r = rules("x86_64", Some(990), false, |p| p.ends_with("sftp-server") || p.ends_with("vsftpd"));
        assert!(r.iter().all(|r| r.contains("auid") && r.contains("key=rustrack-")));
        // Das übliche „auid>=1000“ ließe root aus
        assert!(!r.iter().any(|r| r.contains("auid>=")));
        assert!(r.iter().any(|r| r.contains("exe=/usr/sbin/vsftpd")) && r.iter().any(|r| r.contains("uid=990")) && r.iter().any(|r| r.contains("arch=b32")));
        let arm = rules("aarch64", None, false, |_| false);
        assert!(arm.iter().all(|r| !r.contains("b32") && !r.contains("unlink,") && !r.contains(" open ") && !r.contains("creat")), "{arm:?}");
    }

    #[test]
    fn events_wait_until_they_are_whole() {
        let l = |t: &str, id: u32| format!("type=CWD msg=audit({t}:{id}): cwd=\"/\"\n");
        let text = [l("10.0", 1), l("20.0", 2), l("20.5", 3), "type=CWD msg=au".to_string()].concat();
        assert_eq!(complete(&text, false, false), l("10.0", 1).len());
        assert_eq!(complete(&text, true, false), text.rfind('\n').unwrap() + 1);
        assert_eq!(complete("halb", true, false), 0);
        // Sehr viel auf einmal: Es muss trotzdem weitergehen
        let burst = l("30.0", 1).repeat(1000);
        assert_eq!((complete(&burst, false, false), complete(&burst, false, true)), (0, burst.len()));
    }

    #[test]
    fn a_turned_over_log_is_read_to_its_end() {
        struct Nobody;
        impl System for Nobody {
            fn user(&self, _: u32) -> Option<String> { Some("alex".into()) }
            fn known_name(&self, _: &str) -> bool { true }
            fn root_of(&self, _: u32) -> String { String::new() }
            fn screen(&self) -> Option<(u32, Vec<String>)> { None }
        }
        let dir = std::env::temp_dir().join(format!("rustrack-turn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("audit.log").to_str().unwrap().to_string();
        let run = |id: u32, cmd: &str| format!(
            "type=SYSCALL msg=audit({id}.0:{id}): arch=c000003e syscall=59 success=yes ppid=1 pid={id} auid=1000 uid=1000 euid=1000 ses=3 exe=\"/usr/bin/{cmd}\"\ntype=EXECVE msg=audit({id}.0:{id}): argc=1 a0=\"{cmd}\"\n"
        );
        std::fs::write(&log, run(100, "eins")).unwrap();
        let mut pos = State { on: true, inode: std::fs::metadata(&log).unwrap().ino(), offset: 0 };
        std::fs::rename(&log, format!("{log}.1")).unwrap();
        std::fs::write(&log, run(200, "zwei")).unwrap();
        let (mut t, mut size) = (Trail::default(), 0);
        for _ in 0..5 {
            step(&log, &mut pos, &mut size, &mut t, &Nobody);
        }
        let got: Vec<String> = t.take(None, false).into_iter().map(|e| e.action).collect();
        assert_eq!(got, ["Befehl: eins", "Befehl: zwei"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
