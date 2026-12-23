//! Übersetzt die Zeilen des Linux-Überwachungssystems (auditd) in Einträge fürs Protokoll: wer sich angemeldet hat, welche Befehle
//! liefen und was mit Dateien geschah, egal mit welchem Programm (PuTTY, FileZilla, scp, FTP …). Hier wird nur ausgewertet;
//! Regeln, Lesen und Ein-/Ausschalten stehen in recording.rs.
//!
//! `auid` ist der User, der sich angemeldet hat. Er bleibt auch nach sudo und su derselbe.

use rustrack_shared::protocol::{AuditEntry, AuditKind, FileAction, FileReport};
use rustrack_shared::{AGENT_PATH, BRIDGE_COMMAND, CHECK_COMMAND};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

const UNSET: u32 = u32::MAX;
/// Eine Gruppe gleicher Dateiaktionen gilt als fertig, wenn so viele Sekunden nichts dazukam …
const QUIET: f64 = 2.;
/// … oder sie so lange offen war.
const LONGEST: f64 = 30.;
/// Schreibt ein Programm immer weiter (Spieleserver), kommt nach so vielen Zeilen nur noch eine je Stunde.
const FREE_LINES: u32 = 5;
const SLOW: f64 = 3600.;
const MAX_SESSIONS: usize = 2000;
const MAX_PIDS: usize = 20_000;
const COMMAND_CHARS: usize = 500;

const SFTP: &str = "sftp-server";
const BACKGROUND: &str = "Hintergrunddienst";
/// Programme, die Dateien für andere übertragen und dabei keine Anmeldung im Sinne von auditd haben
pub const SHARES: [(&str, &str); 6] = [
    ("/usr/sbin/vsftpd", "FTP"),
    ("/usr/sbin/proftpd", "FTP"),
    ("/usr/sbin/pure-ftpd", "FTP"),
    ("/usr/bin/pure-ftpd", "FTP"),
    ("/usr/sbin/smbd", "Samba"),
    ("/usr/bin/smbd", "Samba"),
];

type Fields = HashMap<String, String>;

/// Zerlegt `a=1 b="x y" msg='c=2'`. Die übersetzten Felder hinter dem Trennzeichen 0x1D braucht es nicht.
fn fields(line: &str) -> Fields {
    let mut rest = line.split('\u{1d}').next().unwrap_or_default();
    let mut out = Fields::new();
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].rsplit([' ', '\'']).next().unwrap_or_default().to_string();
        rest = &rest[eq + 1..];
        if rest.starts_with('\'') {
            rest = &rest[1..];
            continue;
        }
        let end = if let Some(q) = rest.strip_prefix('"') { q.find('"').map_or(rest.len(), |i| i + 2) } else { rest.find([' ', '\'']).unwrap_or(rest.len()) };
        out.entry(key).or_insert_with(|| rest[..end].to_string());
        rest = &rest[end..];
    }
    out
}

/// Texte stehen in Anführungszeichen oder, bei Leer- und Sonderzeichen, als Hex-Zahl.
fn text(v: &str) -> String {
    if let Some(q) = v.strip_prefix('"') {
        return q.trim_end_matches('"').to_string();
    }
    if !v.is_empty() && v.len().is_multiple_of(2) && v.bytes().all(|b| b.is_ascii_hexdigit()) {
        let b: Vec<u8> = (0..v.len()).step_by(2).filter_map(|i| u8::from_str_radix(&v[i..i + 2], 16).ok()).collect();
        return String::from_utf8_lossy(&b).into_owned();
    }
    v.to_string()
}

struct Item {
    name: String,
    kind: String,
    dir: bool,
}

#[derive(Default)]
struct Event {
    time: f64,
    /// SYSCALL
    call: Option<Fields>,
    cwd: String,
    items: Vec<Item>,
    /// Teile der Befehlszeile: (Nummer, Stück) → Text
    args: BTreeMap<(usize, usize), String>,
    target: Option<Fields>,
    /// openat2 nennt seine Angaben in einer eigenen Zeile
    flags: Option<u64>,
    /// Zeilen anderer Art: Anmeldungen, Änderungen an den Regeln
    other: Vec<(String, Fields)>,
}

/// Kopf einer Zeile: Art, Zeit, Nummer des Ereignisses, Rest
pub fn head(line: &str) -> Option<(&str, f64, u64, &str)> {
    let rest = line.strip_prefix("type=").or_else(|| line.split_once(" type=").map(|p| p.1))?;
    let (kind, rest) = rest.split_once(" msg=audit(")?;
    let (stamp, rest) = rest.split_once("):")?;
    let (time, id) = stamp.split_once(':')?;
    Some((kind, time.parse().ok()?, id.parse().ok()?, rest))
}

fn add(e: &mut Event, kind: &str, rest: &str) {
    let mut f = fields(rest);
    let get = |f: &Fields, k: &str| f.get(k).map(|v| text(v)).unwrap_or_default();
    match kind {
        "SYSCALL" => e.call = Some(f),
        "CWD" => e.cwd = get(&f, "cwd"),
        "PATH" => e.items.push(Item { name: get(&f, "name"), kind: get(&f, "nametype"), dir: f.get("mode").is_some_and(|m| m.trim_start_matches('0').starts_with('4') && m.len() >= 6) }),
        "EXECVE" => {
            for (k, v) in f.drain() {
                // a2 oder, bei sehr langen Argumenten in Stücken, a2[0], a2[1] …
                let Some(k) = k.strip_prefix('a') else { continue };
                let (n, part) = k.trim_end_matches(']').split_once('[').unwrap_or((k, "0"));
                if let (Ok(n), Ok(part)) = (n.parse(), part.parse()) {
                    e.args.insert((n, part), text(&v));
                }
            }
        }
        "OPENAT2" => e.flags = f.get("oflag").and_then(|v| u64::from_str_radix(v, 8).ok()),
        "OBJ_PID" => e.target = Some(f),
        "LOGIN" | "USER_START" | "USER_END" | "USER_AUTH" | "USER_LOGIN" | "CONFIG_CHANGE" | "DAEMON_END" => e.other.push((kind.into(), f)),
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Call {
    Open,
    Remove,
    Rename,
    Link,
    Mkdir,
    Truncate,
    Exec,
    Kill,
}

/// Aufruf und ob sein erstes Argument ein geöffneter Ordner ist (die Varianten mit „at“)
fn call_of(arch: &str, nr: u32) -> Option<(Call, bool)> {
    use Call::*;
    Some(match arch {
        "c000003e" => match nr {
            2 | 85 => (Open, false),
            257 | 437 => (Open, true),
            84 | 87 => (Remove, false),
            263 => (Remove, true),
            82 => (Rename, false),
            264 | 316 => (Rename, true),
            86 => (Link, false),
            265 => (Link, true),
            83 => (Mkdir, false),
            258 => (Mkdir, true),
            76 => (Truncate, false),
            59 | 322 => (Exec, false),
            62 | 200 | 234 | 424 => (Kill, false),
            _ => return None,
        },
        "c00000b7" => match nr {
            56 | 437 => (Open, true),
            35 => (Remove, true),
            38 | 276 => (Rename, true),
            37 => (Link, true),
            34 => (Mkdir, true),
            45 => (Truncate, false),
            221 | 281 => (Exec, false),
            129 | 130 | 131 | 424 => (Kill, false),
            _ => return None,
        },
        // 32-Bit-Programme auf einem 64-Bit-Server
        "40000003" => match nr {
            5 | 8 => (Open, false),
            295 | 437 => (Open, true),
            10 | 40 => (Remove, false),
            301 => (Remove, true),
            38 => (Rename, false),
            302 | 353 => (Rename, true),
            9 => (Link, false),
            303 => (Link, true),
            39 => (Mkdir, false),
            296 => (Mkdir, true),
            92 | 193 => (Truncate, false),
            11 | 358 => (Exec, false),
            37 | 238 | 270 | 424 => (Kill, false),
            _ => return None,
        },
        _ => return None,
    })
}

#[derive(Default)]
struct Session {
    addr: String,
    /// Womit sich der User angemeldet hat, z. B. „SSH“
    how: &'static str,
    /// Bis sshd die Sitzung öffnet, laufen nur Anmeldeskripte des Systems.
    starting: Option<f64>,
    cron: bool,
    /// Dienste des Users (`systemd --user`)
    system: bool,
    rustrack: bool,
    announced: bool,
    /// Shells, in die jemand tippt
    shells: HashSet<u32>,
    /// Programme, die schon im Protokoll stehen oder zu einem gehören: Was sie selbst starten, gehört dazu.
    known: HashMap<u32, f64>,
    /// Befehle hinter sudo: sudo startet sie über einen Zwischenprozess, sonst stünden sie doppelt da.
    sudo: VecDeque<String>,
}

#[derive(PartialEq, Eq, Hash, Clone)]
struct Key {
    session: u32,
    pid: u32,
    user: String,
    via: String,
    action: &'static str,
    dir: String,
}

struct Group {
    action: FileAction,
    first: f64,
    last: f64,
    paths: Vec<String>,
    more: usize,
    to: Option<String>,
    program: Option<String>,
}

pub struct Trail {
    sessions: HashMap<u32, Session>,
    order: VecDeque<u32>,
    groups: HashMap<Key, Group>,
    /// sftp-server benennt um, indem er einen zweiten Namen anlegt und den alten löscht
    links: HashMap<(u32, String), (f64, String)>,
    /// Samba arbeitet mit geöffneten Ordnern: (Prozess, Nummer) → Pfad
    fds: HashMap<(u32, u32), String>,
    /// Schon gemeldete Cron-Befehle und abgelehnte Anmeldungen mit dem Zeitpunkt
    told: HashMap<String, f64>,
    /// Wie viele Zeilen ein Programm (Sitzung, Prozess, Aktion) schon hat
    lines: HashMap<(u32, u32, &'static str), u32>,
    out: Vec<(f64, AuditEntry)>,
}

/// Was die Auswertung vom Server wissen muss
pub trait System {
    fn user(&self, uid: u32) -> Option<String>;
    fn known_name(&self, name: &str) -> bool;
    /// Wurzelordner eines eingesperrten Prozesses (chroot), sonst leer
    fn root_of(&self, pid: u32) -> String;
    /// Linux-User des Bildschirms und wer ihn gerade steuert
    fn screen(&self) -> Option<(u32, Vec<String>)>;
}

fn base(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

fn parent(path: &str) -> &str {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) => "/",
        Some((p, _)) => p,
        None => "",
    }
}

fn under(path: &str, dirs: &[&str]) -> bool {
    dirs.iter().any(|d| path.strip_prefix(d).is_some_and(|r| r.is_empty() || r.starts_with('/')))
}

/// Liegt das Programm dort, wo nur root etwas ablegen kann? Sonst könnte sich ein eigenes Programm „ls“ nennen.
fn system_program(exe: &str) -> bool {
    under(exe, &["/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/lib", "/usr/libexec", "/lib"])
}

fn normal(path: &str) -> String {
    let mut out: Vec<&str> = vec![];
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => drop(out.pop()),
            p => out.push(p),
        }
    }
    format!("/{}", out.join("/"))
}

/// `name.1a2b3c4d.teil` → `name`: So heißen Dateien, solange RustRack sie überträgt oder speichert.
fn without_part<'a>(path: &'a str, end: &str) -> Option<&'a str> {
    let (name, id) = path.strip_suffix(end)?.rsplit_once('.')?;
    (id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

/// `.name.Ab12Cd` → `name`
fn rsync_part(path: &str) -> Option<&str> {
    let (name, id) = base(path).strip_prefix('.')?.rsplit_once('.')?;
    (id.len() == 6 && id.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(name)
}

const SHELLS: [&str; 16] = ["sh", "bash", "rbash", "dash", "zsh", "fish", "ksh", "ksh93", "mksh", "ash", "csh", "tcsh", "bsd-csh", "nu", "busybox", "rustrack-agent"];

#[derive(Debug, PartialEq)]
enum Shell {
    /// Jemand tippt hinein
    Interactive,
    /// `sh -c "…"`
    Text(String),
}

/// Was für eine Shell ist das? Es zählt das Programm selbst, denn als was es sich ausgibt (`args[0]`), bestimmt der User.
fn shell(exe: &str, args: &[String]) -> Option<Shell> {
    if !SHELLS.contains(&base(exe)) || !(system_program(exe) || exe.starts_with("/usr/local/")) {
        // Eine eigene Kopie der Shell im Home sähe ohne Argumente so aus
        return (args.len() == 1 && !system_program(exe)).then_some(Shell::Interactive);
    }
    let mut rest = args.get(1..)?.iter();
    if base(exe) == "busybox" {
        let applet = if base(&args[0]) == "busybox" { rest.next()?.as_str() } else { base(args[0].trim_start_matches('-')) };
        if !matches!(applet, "sh" | "ash") {
            return None;
        }
    }
    if exe == AGENT_PATH && !args[0].starts_with('-') && args.get(1).is_none_or(|a| a != "-c") {
        return None;
    }
    let mut command = false;
    while let Some(a) = rest.next() {
        if a == "--" {
            break;
        }
        if matches!(a.trim_start_matches('-'), "rcfile" | "init-file") {
            rest.next();
            continue;
        }
        if !a.starts_with(['-', '+']) {
            // erstes Wort ohne Strich: der Befehl oder eine Skriptdatei
            return command.then(|| Shell::Text(a.clone()));
        }
        command |= !a.starts_with("--") && a.starts_with('-') && a.contains('c');
    }
    match rest.next() {
        Some(a) if command => Some(Shell::Text(a.clone())),
        Some(_) => None,
        None if command => None,
        None => Some(Shell::Interactive),
    }
}

/// Programme, aus denen heraus jemand weitere Befehle tippen kann: Was sie starten, zählt wie in einer Shell.
fn hosts_commands(exe: &str, args: &[String]) -> bool {
    let name = base(exe);
    ["vi", "vim", "nvim", "less", "more", "most", "mc", "emacs", "nano", "ranger", "gdb", "ftp", "sftp"].iter().any(|p| name == *p || name.starts_with(&format!("{p}.")) || name.starts_with(&format!("{p}-")))
        || (args.len() == 1 && ["python", "perl", "ruby", "node", "lua", "php", "irb", "ipython"].iter().any(|p| name.starts_with(p)))
}

/// Was RustRack selbst und die Startdateien der Shell aufrufen, und reines Ansehen. Alles andere kommt ins Protokoll.
fn boring(exe: &str, args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    if exe == AGENT_PATH {
        return matches!(a.get(1..), Some(["bridge"] | ["version"]));
    }
    if !system_program(exe) {
        return false;
    }
    if exe.starts_with("/usr/lib/systemd/user-environment-generators/") {
        return true;
    }
    // Das echte Programm, nicht der Name, den es sich gibt. Sammelprogramme entscheiden dagegen selbst nach diesem Namen.
    let name = if matches!(base(exe), "coreutils" | "busybox" | "toybox") { base(a.first().copied().unwrap_or_default()) } else { base(exe) };
    match (name, a.get(1..).unwrap_or_default()) {
        (SFTP, []) | ("df", ["-P", "-T", "-k"]) | ("systemctl", ["is-active", "--quiet", _] | ["--user", "set-environment" | "unset-environment", ..]) => true,
        ("systemd-executor", _) | ("id", _) | ("locale", []) | ("dircolors", _) | ("clear_console", _) | ("tty", _) | ("groups", _) => true,
        ("dash" | "bash" | "sh", ["/usr/bin/lesspipe" | "/bin/lesspipe" | "/usr/bin/clear_console", ..]) => true,
        ("run-parts", r) => r.first() == Some(&"--list"),
        ("ls" | "clear" | "whoami" | "uname" | "hostname" | "basename" | "dirname" | "tput" | "stty" | "mesg" | "sleep", _) => true,
        _ => false,
    }
}

/// Gibt sich ein Programm als ein anderes aus (`exec -a`)? Übliche Zweitnamen wie python3 → python3.13 zählen nicht.
fn disguised(exe: &str, args: &[String]) -> bool {
    let (real, name) = (base(exe), base(args.first().map_or("", |a| a.trim_start_matches('-'))));
    let shells = |n: &str| SHELLS.contains(&n);
    !(real.contains(name) && !name.is_empty() || name.contains(real) || (shells(real) && shells(name)) || matches!(real, "coreutils" | "toybox"))
}

/// Passwörter in Befehlszeilen nicht mitschreiben, soweit sie sich erkennen lassen
fn masked(args: &[String]) -> Vec<String> {
    let mysql = args.iter().take(4).any(|a| base(a).starts_with("mysql") || base(a).starts_with("mariadb"));
    let mut hide = false;
    args.iter()
        .map(|a| {
            if std::mem::take(&mut hide) {
                return "***".into();
            }
            let low = a.to_lowercase();
            let secret = |k: &str| ["password", "passwd", "passphrase", "token", "secret", "api-key", "apikey", "api_key"].iter().any(|s| k.ends_with(s));
            match a.split_once('=') {
                Some((k, _)) if secret(&k.to_lowercase()) => format!("{k}=***"),
                None if a.starts_with("--") && secret(&low) => {
                    hide = true;
                    a.clone()
                }
                _ if mysql && a.len() > 2 && a.starts_with("-p") => "-p***".into(),
                _ => a.clone(),
            }
        })
        .collect()
}

fn quoted(a: &str) -> String {
    let plain = !a.is_empty() && a.chars().all(|c| c.is_alphanumeric() || "-_./=:,+@%*~".contains(c));
    if plain { a.into() } else { format!("'{}'", a.replace('\'', "'\\''")) }
}

/// Steuert der Befehl Dienste? Dann gehört er zu „wer hat was gestartet und gestoppt“.
fn about_services(line: &str) -> bool {
    let words: Vec<&str> = line.split(|c: char| c.is_whitespace() || ";&|'\"()".contains(c)).filter(|w| !w.is_empty()).collect();
    const VERBS: [&str; 13] =
        ["start", "stop", "restart", "reload", "kill", "enable", "disable", "mask", "unmask", "reboot", "poweroff", "try-restart", "reload-or-restart"];
    words.iter().enumerate().any(|(i, w)| match base(w) {
        "systemctl" | "service" | "docker" | "podman" => words[i + 1..].iter().take(6).any(|v| VERBS.contains(v)),
        "reboot" | "shutdown" | "poweroff" | "halt" => i == 0 || matches!(base(words[i - 1]), "sudo"),
        _ => false,
    })
}

/// Gegenseite von scp und rsync: ob der Server sendet, und welche Pfade. Bei allem Ungewöhnlichen `None`, dann steht der Befehl da.
fn transfer_paths(line: &str, cwd: &str) -> Option<(bool, Vec<String>)> {
    if line.contains([';', '&', '|', '<', '>', '`', '$', '\n', '(']) {
        return None;
    }
    let mut words = line.split(' ').filter(|w| !w.is_empty());
    let (sends, paths): (bool, Vec<&str>) = match words.next()? {
        "scp" => {
            let (flags, rest): (Vec<&str>, Vec<&str>) = words.partition(|w| w.starts_with('-'));
            let sends = flags.contains(&"-f");
            if !sends && !flags.contains(&"-t") {
                return None;
            }
            // Leerzeichen im Namen: lieber ein Pfad als mehrere falsche
            (sends, vec![&line[line.find(&format!(" {}", rest.first()?))? + 1..]])
        }
        "rsync" => {
            let all: Vec<&str> = words.collect();
            if all.first() != Some(&"--server") {
                return None;
            }
            let dot = all.iter().position(|w| *w == ".")?;
            (all.contains(&"--sender"), all[dot + 1..].to_vec())
        }
        _ => return None,
    };
    let full = |p: &str| if p.starts_with('/') { normal(p) } else { normal(&format!("{cwd}/{p}")) };
    Some((sends, paths.into_iter().map(full).collect()))
}

fn cut(s: &str, max: usize) -> String {
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if s.chars().count() <= max { s } else { s.chars().take(max - 1).chain(['…']).collect() }
}

impl Default for Trail {
    fn default() -> Self {
        Trail { sessions: HashMap::new(), order: VecDeque::new(), groups: HashMap::new(), links: HashMap::new(), fds: HashMap::new(), told: HashMap::new(), lines: HashMap::new(), out: vec![] }
    }
}

impl Trail {
    /// Nichts mehr offen, was bei einem Neustart verloren ginge
    pub fn idle(&self) -> bool {
        self.links.is_empty() && self.groups.iter().all(|(k, g)| self.slow(k, g))
    }

    fn slow(&self, k: &Key, g: &Group) -> bool {
        g.program.is_some() && self.lines.get(&(k.session, k.pid, k.action)).is_some_and(|n| *n >= FREE_LINES)
    }

    /// Nimmt vollständige Ereignisse entgegen (Zeilen in der Reihenfolge der Datei).
    pub fn feed<'a>(&mut self, lines: impl Iterator<Item = &'a str>, sys: &dyn System) {
        // Die Nummern beginnen nach einem Neustart des Servers von vorn, eindeutig sind sie nur mit der Zeit
        let mut events: BTreeMap<(u64, u64), Event> = BTreeMap::new();
        for l in lines {
            if let Some((kind, time, id, rest)) = head(l) {
                let e = events.entry(((time * 1000.).round() as u64, id)).or_default();
                e.time = time;
                add(e, kind, rest);
            }
        }
        for e in events.into_values() {
            self.event(e, sys);
        }
    }

    /// Gibt fertige Einträge ab. `hurry`: auch, was noch offen ist, außer bei Dauerläufern. `now` = `None`: wirklich alles.
    pub fn take(&mut self, now: Option<f64>, hurry: bool) -> Vec<AuditEntry> {
        let due = |first: f64, last: f64| now.is_none_or(|n| hurry || n - last > QUIET || n - first > LONGEST);
        let mut ready: Vec<(Key, Group)> = vec![];
        let keys: Vec<Key> = self.groups.iter().filter(|(k, g)| if self.slow(k, g) { now.is_none_or(|n| n - g.first > SLOW) } else { due(g.first, g.last) }).map(|(k, _)| k.clone()).collect();
        for k in keys {
            if let Some(g) = self.groups.remove(&k) {
                ready.push((k, g));
            }
        }
        self.links.retain(|_, l| !due(l.0, l.0));
        if self.lines.len() > MAX_PIDS {
            self.lines.clear();
        }
        for (k, g) in ready {
            if g.program.is_some() {
                *self.lines.entry((k.session, k.pid, k.action)).or_default() += 1;
            }
            let report = FileReport { action: g.action, more: g.more, to: g.to, error: None, paths: g.paths };
            if ["Cron", BACKGROUND].contains(&k.via.as_str()) && !self.first(format!("{}\0{}\0{:?}", k.user, k.action, report.paths), g.first, 24. * 3600.) {
                continue;
            }
            let program = g.program.map(|p| format!(" ({p})")).unwrap_or_default();
            self.say(g.first, k.user, k.via, AuditKind::File, report.text() + &program, None);
        }
        if let Some(n) = now {
            self.told.retain(|_, t| n - *t < 24. * 3600.);
        }
        let mut out = std::mem::take(&mut self.out);
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out.into_iter().map(|e| e.1).collect()
    }

    fn session(&mut self, id: u32) -> &mut Session {
        if !self.sessions.contains_key(&id) {
            self.order.push_back(id);
            if self.order.len() > MAX_SESSIONS
                && let Some(old) = self.order.pop_front()
            {
                self.sessions.remove(&old);
            }
        }
        self.sessions.entry(id).or_default()
    }

    fn say(&mut self, time: f64, user: String, via: String, kind: AuditKind, action: String, error: Option<String>) {
        self.out.push((time, AuditEntry { time: time as u64, user, action, error, via, kind }));
    }

    fn event(&mut self, e: Event, sys: &dyn System) {
        for (kind, f) in &e.other {
            self.login(e.time, kind, f, sys);
        }
        let Some(c) = &e.call else { return };
        let num = |k: &str| c.get(k).and_then(|v| v.parse::<u32>().ok()).unwrap_or(UNSET);
        let nr = num("syscall");
        let Some((call, at)) = call_of(c.get("arch").map_or("", String::as_str), nr) else { return };
        if c.get("success").is_some_and(|s| s != "yes") {
            return;
        }
        let (auid, euid, ses, pid) = (num("auid"), num("euid"), num("ses"), num("pid"));
        let exe = c.get("exe").map(|v| text(v)).unwrap_or_default();
        let share = SHARES.iter().find(|s| s.0 == exe).map(|s| s.1);
        // Wer war es? Der angemeldete User, sonst (FTP, Samba) der, als der das Programm arbeitet, sonst wer den Bildschirm steuert
        let (user, via, id) = if auid != UNSET {
            let s = self.session(ses);
            if s.starting.is_some_and(|t| e.time - t < 20.) {
                return;
            }
            s.starting = None;
            let transfer = base(&exe) == SFTP;
            let how = if s.rustrack { "RustRack" } else if s.cron { "Cron" } else if s.system { BACKGROUND } else if transfer { "SFTP" } else { s.how };
            let via = [how, s.addr.as_str()].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ");
            (sys.user(auid).unwrap_or_else(|| auid.to_string()), via, ses)
        } else if let Some(share) = share {
            if euid == 0 {
                return;
            }
            (sys.user(euid).unwrap_or_else(|| euid.to_string()), share.to_string(), UNSET)
        } else if let Some((_, who)) = sys.screen().filter(|s| s.0 == num("uid")) {
            let name = if let [one] = &who[..] { one.clone() } else { sys.user(euid).unwrap_or_default() };
            (name, if who.len() > 1 { format!("Bildschirm · {}", who.join(", ")) } else { "Bildschirm".into() }, UNSET)
        } else {
            return;
        };
        match call {
            Call::Exec => {
                let mut args: Vec<String> = vec![];
                for ((n, _), part) in &e.args {
                    if args.len() <= *n { args.push(part.clone()) } else { args[*n] += part }
                }
                self.exec(e.time, id, pid, num("ppid"), &exe, args, &e.cwd, user, via, euid == 0 && auid != 0);
            }
            Call::Kill => self.kill(&e, c, nr, ses, &exe, user, via),
            _ => self.file(&e, c, call, at, id, pid, &exe, share.is_some(), user, via, sys),
        }
    }

    fn login(&mut self, time: f64, kind: &str, f: &Fields, sys: &dyn System) {
        let get = |k: &str| f.get(k).map(|v| text(v)).unwrap_or_default();
        let num = |k: &str| f.get(k).and_then(|v| v.parse::<u32>().ok()).unwrap_or(UNSET);
        let (ses, auid, exe) = (num("ses"), num("auid"), get("exe"));
        let addr = Some(get("addr")).filter(|a| a != "?" && !a.is_empty()).map(|a| a.trim_start_matches("::ffff:").to_string()).unwrap_or_default();
        let program = base(&exe).to_string();
        let how = match program.as_str() {
            p if p.starts_with("sshd") || p == "dropbear" => "SSH",
            "login" | "agetty" => "Konsole am Server",
            "cockpit-session" => "Cockpit",
            _ => "",
        };
        let name = |uid: u32| sys.user(uid).unwrap_or_else(|| uid.to_string());
        let ok = get("res") == "success";
        match kind {
            "LOGIN" if ses != UNSET => *self.session(ses) = Session { starting: Some(time), ..Default::default() },
            "USER_START" if ses != UNSET && ok => {
                let s = self.session(ses);
                // sudo und su öffnen in derselben Sitzung noch eine; sie stehen schon als Befehl im Protokoll
                if s.announced || matches!(program.as_str(), "sudo" | "su" | "runuser" | "pkexec") {
                    return;
                }
                (s.starting, s.announced) = (None, true);
                s.cron = matches!(program.as_str(), "cron" | "crond" | "atd" | "anacron");
                s.system = program.starts_with("systemd");
                (s.how, s.addr) = (how, addr);
                if !s.cron && !s.system {
                    let via = s.via(&program);
                    self.say(time, name(auid), via, AuditKind::Login, "Anmelden".into(), None);
                }
            }
            "USER_END" if ses != UNSET => {
                let s = self.session(ses);
                if s.announced && !s.cron && !s.system && !how.is_empty() {
                    s.announced = false;
                    let via = s.via(&program);
                    self.say(time, name(auid), via, AuditKind::Login, "Abmelden".into(), None);
                }
            }
            "USER_AUTH" => {
                let acct = get("acct");
                let share = SHARES.iter().find(|s| s.0 == exe).map(|s| s.1);
                let via = [share.unwrap_or(if how.is_empty() { &program } else { how }), &addr].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ");
                if ok && share.is_some() {
                    self.say(time, acct, via, AuditKind::Login, "Anmelden".into(), None);
                } else if !ok && sys.known_name(&acct) && self.first(format!("{acct}\0{via}"), time, 3600.) {
                    // Rateversuche aus dem Internet: nur bei Usern, die es gibt, und je Adresse einmal in der Stunde
                    self.say(time, acct, via, AuditKind::Login, "Anmelden".into(), Some("Anmeldung abgelehnt.".into()));
                }
            }
            // Von einem Menschen abgeschaltet; der Agent selbst hat keine Anmeldung
            "CONFIG_CHANGE" if auid != UNSET && get("op") == "remove_rule" && get("key").starts_with("rustrack-") => {
                if self.first(format!("regeln\0{auid}"), time, 60.) {
                    self.say(time, name(auid), String::new(), AuditKind::Other, "Aufzeichnung abschalten (am Agent vorbei)".into(), None);
                }
            }
            "DAEMON_END" if auid != UNSET => self.say(time, name(auid), String::new(), AuditKind::Other, "Aufzeichnung anhalten (auditd beendet)".into(), None),
            _ => {}
        }
    }

    /// Wahr beim ersten Mal und dann erst wieder nach `every` Sekunden
    fn first(&mut self, what: String, time: f64, every: f64) -> bool {
        if self.told.len() > 5000 {
            self.told.clear();
        }
        let old = self.told.get(&what).copied();
        let new = old.is_none_or(|t| time - t > every);
        if new {
            self.told.insert(what, time);
        }
        new
    }

    #[allow(clippy::too_many_arguments)]
    fn exec(&mut self, time: f64, id: u32, pid: u32, ppid: u32, exe: &str, args: Vec<String>, cwd: &str, user: String, via: String, root: bool) {
        let s = self.session(id);
        if s.known.len() > MAX_PIDS {
            s.known.clear();
        }
        let (by_shell, by_known, was_known) = (s.shells.contains(&ppid), s.known.contains_key(&ppid), s.known.get(&pid).is_some_and(|t| time - t < 2.));
        s.shells.remove(&pid);
        self.lines.retain(|k, _| k.1 != pid);
        let s = self.session(id);
        let what = shell(exe, &args);
        let real = if disguised(exe, &args) { format!(" [{}]", cut(exe, 100)) } else { String::new() };
        if let Some(Shell::Interactive) = what {
            s.shells.insert(pid);
            s.known.remove(&pid);
            // Die Shell der Anmeldung selbst ist keine Meldung wert, eine von Hand gestartete schon
            if !by_shell {
                return;
            }
        }
        // Läuft immer wieder von allein: jeden Befehl nur einmal am Tag melden
        if s.cron || s.system {
            s.known.insert(pid, time);
            let own = system_program(exe) && base(exe).starts_with("systemd");
            if own {
                s.known.remove(&pid);
            }
            let line = match what {
                Some(Shell::Text(t)) => masked(&t.split(' ').map(String::from).collect::<Vec<_>>()).join(" "),
                _ => masked(&args).iter().map(|a| quoted(a)).collect::<Vec<_>>().join(" "),
            };
            if !by_known && !was_known && !own && !boring(exe, &args) && self.first(format!("{user}\0{line}"), time, 24. * 3600.) {
                self.say(time, user, via, AuditKind::Command, format!("Befehl: {}", cut(&line, COMMAND_CHARS)), None);
            }
            return;
        }
        // Gehört zu einem Befehl, der schon dasteht: was ein Skript startet, oder `sh -c` ersetzt sich durch das Programm
        if by_known || was_known {
            s.known.insert(pid, time);
            return;
        }
        let whole = args.join(" ");
        if !by_shell && s.sudo.iter().any(|l| l.ends_with(&format!(" {whole}"))) {
            s.known.insert(pid, time);
            return;
        }
        if system_program(exe) && matches!(base(exe), "sudo" | "doas") {
            s.sudo.push_back(format!(" {whole}"));
            if s.sudo.len() > 20 {
                s.sudo.pop_front();
            }
        }
        let line = match what {
            // scp und rsync starten ihre Gegenseite über die Shell des Users
            Some(Shell::Text(t)) if transfer_paths(&t, cwd).is_some() => {
                s.known.insert(pid, time);
                // Hochgeladenes meldet der Kernel Datei für Datei
                if let Some((true, paths)) = transfer_paths(&t, cwd) {
                    let r = FileReport { action: FileAction::Download, more: paths.len().saturating_sub(5), to: None, error: None, paths: paths.into_iter().take(5).collect() };
                    self.say(time, user, via, AuditKind::File, format!("{} ({})", r.text(), base(t.split(' ').next().unwrap_or_default())), None);
                }
                return;
            }
            Some(Shell::Text(t)) => {
                if t == BRIDGE_COMMAND {
                    s.rustrack = true;
                }
                // Nicht als bekannt merken: Hinge an so einem Text noch etwas anderes, käme es als eigener Befehl ins Protokoll
                let own = t == BRIDGE_COMMAND || t == CHECK_COMMAND || t == "LC_ALL=C df -P -T -k 2>/dev/null" || (system_program(&t) && base(&t) == SFTP && t.chars().all(|c| c.is_ascii_alphanumeric() || "/-_.".contains(c))) || (t.starts_with("cd -- ") && t.ends_with("; exec \"${SHELL:-/bin/sh}\" -l"));
                if own {
                    return;
                }
                masked(&t.split(' ').map(String::from).collect::<Vec<_>>()).join(" ")
            }
            _ if boring(exe, &args) => return,
            _ => masked(&args).iter().map(|a| quoted(a)).collect::<Vec<_>>().join(" "),
        };
        if hosts_commands(exe, &args) {
            s.shells.insert(pid);
        }
        if !s.shells.contains(&pid) {
            s.known.insert(pid, time);
        }
        // Schleifen in einem Skript: Der Zwischenprozess ist unbekannt, derselbe Befehl käme hundertfach
        if !by_shell && !self.first(format!("{id}\0{line}"), time, 60.) {
            return;
        }
        let kind = if about_services(&line) { AuditKind::Service } else { AuditKind::Command };
        let root = if root && !matches!(base(exe), "sudo" | "su" | "pkexec" | "doas" | "passwd") { " (als root)" } else { "" };
        self.say(time, user, via, kind, format!("Befehl: {}{real}{root}", cut(&line, COMMAND_CHARS)), None);
    }

    fn kill(&mut self, e: &Event, c: &Fields, nr: u32, ses: u32, exe: &str, user: String, via: String) {
        let Some(t) = &e.target else { return };
        // Zahlen nie durch `text`: Dort wäre „4627“ ein Hex-Text
        let raw = |k: &str| t.get(k).cloned().unwrap_or_default();
        // Beim Aufruf für einzelne Threads steht das Signal an dritter Stelle
        let place = if matches!(nr, 234 | 131 | 270) { "a2" } else { "a1" };
        let sig = c.get(place).and_then(|v| u32::from_str_radix(v, 16).ok()).unwrap_or(0);
        let own = raw("oses").parse() == Ok(ses) && ses != UNSET;
        let helper = system_program(exe) && matches!(base(exe), "sudo" | "su" | "systemd" | "systemctl" | "sshd" | "sshd-session" | "login");
        if own || helper || !matches!(sig, 1 | 2 | 3 | 6 | 9 | 15) {
            return;
        }
        let how = if sig == 9 { " (sofort)" } else { "" };
        self.say(e.time, user, via, AuditKind::Service, format!("Prozess {} ({}) beenden{how}", cut(&text(&raw("ocomm")), 64), raw("opid")), None);
    }

    #[allow(clippy::too_many_arguments)]
    fn file(&mut self, e: &Event, c: &Fields, call: Call, at: bool, id: u32, pid: u32, exe: &str, share: bool, user: String, via: String, sys: &dyn System) {
        if exe == AGENT_PATH {
            return;
        }
        let program = base(exe);
        let ssh = program.starts_with("sshd");
        let transfer = share || ssh || (matches!(program, SFTP | "scp" | "rsync") && system_program(exe));
        if system_program(exe)
            && matches!(program, "dpkg" | "apt" | "apt-get" | "dpkg-deb" | "rpm" | "dnf" | "dnf5" | "yum" | "pacman" | "sudo" | "su" | "login" | "cron" | "crond" | "systemd" | "systemd-executor" | "systemctl" | "unix_chkpwd" | "journalctl")
        {
            // Pakete und Anmeldung: Der Befehl selbst steht im Protokoll
            return;
        }
        let hex = |k: &str| c.get(k).and_then(|v| u64::from_str_radix(v, 16).ok()).unwrap_or(0);
        // Relativ zu einem geöffneten Ordner: Der steht nicht im Ereignis, also keinen Pfad erfinden
        let loose = at && (hex("a0") as u32) != (-100i32) as u32;
        let root = if share || ssh { sys.root_of(pid) } else { String::new() };
        // Bei Samba sind alle geöffneten Ordner bekannt; beim Umbenennen steht der des Ziels an dritter Stelle
        let opened = |fd: u64| self.fds.get(&(pid, fd as u32)).filter(|_| share);
        let full = |i: &Item| {
            let place = if i.kind == "CREATE" && matches!(call, Call::Rename | Call::Link) { "a2" } else { "a0" };
            if let Some(p) = i.name.strip_prefix("/proc/self/fd/").and_then(|n| opened(n.parse().ok()?)) {
                p.clone()
            } else if let Some(dir) = opened(hex(place)).filter(|_| at && !i.name.starts_with('/') && hex(place) as u32 != (-100i32) as u32) {
                normal(&format!("{dir}/{}", i.name))
            } else if i.name.starts_with('/') {
                format!("{root}{}", normal(&i.name))
            } else if loose || e.cwd.is_empty() {
                format!("…/{}", i.name.trim_start_matches("./"))
            } else {
                format!("{root}{}", normal(&format!("{}/{}", e.cwd, i.name)))
            }
        };
        let named = || e.items.iter().filter(|i| i.kind != "PARENT" && i.name != "(null)");
        let made = named().find(|i| i.kind == "CREATE");
        let gone = named().find(|i| i.kind == "DELETE");
        let Some(first) = named().next() else { return };

        let (action, path, to) = match call {
            Call::Open => {
                let flags = match c.get("syscall").map(String::as_str) {
                    // creat() hat keine Angabe, schreibt aber immer
                    Some("85" | "8") if !at => 1,
                    Some("437") => e.flags.unwrap_or(0),
                    _ => hex(if at { "a2" } else { "a1" }),
                };
                let i = made.unwrap_or(first);
                let p = full(i);
                if share && let Some(fd) = c.get("exit").and_then(|v| v.parse().ok()) {
                    if self.fds.len() > MAX_PIDS {
                        self.fds.clear();
                    }
                    self.fds.insert((pid, fd), p.clone());
                }
                if i.dir {
                    return;
                }
                // O_PATH: nur nachsehen, ohne den Inhalt zu öffnen
                if flags & 0x200000 != 0 {
                    return;
                }
                // Mit diesem Zusatz (O_CLOEXEC) öffnet die Systembibliothek ihre eigenen Dateien, etwa die Userliste
                if flags & 3 == 0 && (!transfer || (flags & 0x80000 != 0 && !share)) {
                    return;
                }
                if flags & 3 == 0 {
                    (FileAction::Download, p, None)
                } else if let Some(name) = without_part(&p, ".teil") {
                    (FileAction::Upload, name.to_string(), None)
                } else if let Some(name) = without_part(&p, ".rustrack") {
                    (FileAction::Edit, name.to_string(), None)
                } else {
                    (if transfer { FileAction::Upload } else { FileAction::Edit }, p, None)
                }
            }
            Call::Truncate => (FileAction::Edit, full(first), None),
            Call::Mkdir => (FileAction::NewFolder, full(made.unwrap_or(first)), None),
            Call::Remove => {
                let p = full(gone.unwrap_or(first));
                match self.links.remove(&(pid, p.clone())) {
                    Some((_, to)) => (FileAction::Move, p, Some(to)),
                    None => (FileAction::Delete, p, None),
                }
            }
            Call::Rename => (FileAction::Move, full(gone.unwrap_or(first)), named().last().filter(|i| i.kind != "DELETE").or(made).map(full)),
            Call::Link => {
                if let Some(m) = made.filter(|_| transfer) {
                    self.links.insert((pid, full(first)), (e.time, full(m)));
                }
                return;
            }
            Call::Exec | Call::Kill => return,
        };
        let noise = under(&path, &["/dev", "/proc", "/sys"])
            || (share && action == FileAction::Download && under(&path, &["/etc", "/usr", "/lib", "/lib64", "/run", "/var/lib/samba"]))
            || (ssh && under(&path, &["/etc", "/run", "/var/log", "/var/lib", "/usr", "/lib", "/tmp"]))
            || (!transfer && under(&path, &["/run", "/tmp", "/var/tmp", "/var/lib/systemd", "/var/lib/sudo", "/var/cache"]))
            || (!transfer && action == FileAction::Edit && (under(&path, &["/var/log"]) || path.contains("/.cache/") || path.ends_with(".swp") || path.ends_with(".swpx")
                || matches!(base(&path), ".bash_history" | ".zsh_history" | ".lesshst" | ".viminfo" | ".python_history" | ".sudo_as_admin_successful" | ".Xauthority")));
        if noise {
            return;
        }
        // rsync überträgt nach `.name.Ab12Cd` und benennt am Ende um: Erst das ist die Datei
        let (action, path, to) = match (program == "rsync" && transfer).then(|| rsync_part(&path)).flatten() {
            Some(_) if action == FileAction::Upload => return,
            Some(name) if action == FileAction::Move && to.as_deref().is_some_and(|t| base(t) == name) => (FileAction::Upload, to.unwrap_or_default(), None),
            _ => (action, path, to),
        };
        // Samba legt Ordner unter einem Zwischennamen an, Pure-FTPd löscht über einen
        let (action, path, to) = match action {
            FileAction::NewFolder if share && base(&path).starts_with(".::TMPNAME:") => return,
            FileAction::Move if share && base(&path).starts_with(".::TMPNAME:") => (FileAction::NewFolder, to.unwrap_or_default(), None),
            FileAction::Move if share && to.as_deref().is_some_and(|t| base(t).starts_with(".pureftpd-rename.")) => (FileAction::Delete, path, None),
            FileAction::Delete if share && base(&path).starts_with(".pureftpd-rename.") => return,
            _ => (action, path, to),
        };
        // Das Ende einer Übertragung von RustRack: Sie steht schon seit ihrem Anfang da
        if action == FileAction::Move && [".teil", ".rustrack"].iter().any(|x| without_part(&path, x).is_some_and(|n| to.as_deref() == Some(n))) {
            return;
        }
        let (action, to) = match to {
            Some(t) if parent(&t) == parent(&path) => (FileAction::Rename, Some(t)),
            // In einen anderen Ordner, unter demselben Namen: Der Ordner reicht
            Some(t) if base(&t) == base(&path) => (FileAction::Move, Some(parent(&t).to_string())),
            t => (action, t),
        };
        let dir = match action {
            FileAction::Rename => parent(&path).to_string(),
            FileAction::Move => to.clone().unwrap_or_default(),
            // Bei Übertragungen je Ordner eine Zeile, bei anderen Programmen eine je Programmlauf
            _ if transfer => parent(&path).to_string(),
            _ => String::new(),
        };
        // Jede Umbenennung hat ihr eigenes Ziel, viele hintereinander sollen trotzdem eine Zeile bleiben
        let (path, to) = match (action, to) {
            (FileAction::Rename, Some(t)) => (format!("{path} → {t}"), None),
            other => (path, other.1),
        };
        let key = Key { session: id, pid, user, via, action: action.label(), dir };
        let program = (!transfer).then(|| cut(program, 64));
        let g = self.groups.entry(key).or_insert(Group { action, first: e.time, last: e.time, paths: vec![], more: 0, to, program });
        g.last = e.time;
        if !g.paths.contains(&path) {
            if g.paths.len() < 5 { g.paths.push(path) } else { g.more += 1 }
        }
    }
}

impl Session {
    fn via(&self, program: &str) -> String {
        [if self.how.is_empty() { program } else { self.how }, self.addr.as_str()].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Users;
    impl System for Users {
        fn user(&self, uid: u32) -> Option<String> {
            match uid {
                0 => Some("root".into()),
                1000 => Some("alex".into()),
                1001 => Some("gast".into()),
                _ => None,
            }
        }
        fn known_name(&self, name: &str) -> bool {
            ["root", "alex", "gast"].contains(&name)
        }
        fn root_of(&self, _: u32) -> String {
            String::new()
        }
        fn screen(&self) -> Option<(u32, Vec<String>)> {
            Some((990, vec!["gast".into()]))
        }
    }

    fn show(e: &AuditEntry) -> String {
        let error = e.error.as_ref().map(|e| format!(" !! {e}")).unwrap_or_default();
        format!("{:?} | {} | {} | {}{error}", e.kind, e.user, e.via, e.action)
    }

    fn run(text: &str) -> Vec<String> {
        let mut t = Trail::default();
        t.feed(text.lines(), &Users);
        t.take(None, false).iter().map(show).collect()
    }

    /// Echte Zeilen aus einem Debian 13: SFTP, FTP, Shell mit sudo
    #[test]
    fn real_sessions() {
        let got = run(include_str!("../testdata/audit.log"));
        let has = |l: &str| assert!(got.iter().any(|g| g == l), "{l} fehlt in\n{}", got.join("\n"));
        has("Login | alex | SSH · 10.0.2.2 | Anmelden");
        has("File | alex | SFTP · 10.0.2.2 | Herunterladen: /home/alex/w/a.txt");
        has("File | alex | SFTP · 10.0.2.2 | Hochladen: /home/alex/w/up.txt");
        has("File | alex | SFTP · 10.0.2.2 | Umbenennen: /home/alex/w/a.txt → /home/alex/w/neu.txt");
        has("File | alex | SFTP · 10.0.2.2 | Verschieben: /home/alex/w/b ä.txt → /home/alex/w/d/b.txt");
        has("File | alex | SFTP · 10.0.2.2 | Löschen: /home/alex/w/up.txt");
        has("File | alex | SSH · 10.0.2.2 | Herunterladen: /home/alex/w/neu.txt (scp)");
        has("Login | alex | FTP · 127.0.0.1 | Anmelden");
        has("File | alex | FTP | Hochladen: /home/alex/ftp.txt");
        has("Service | alex | SSH · 10.0.2.2 | Befehl: sudo -S -p '' systemctl stop cron");
        assert_eq!(got.iter().filter(|g| g.contains("stop cron")).count(), 1, "{got:?}");
        assert!(!got.iter().any(|g| g.contains("(null)") || g.contains("/etc/")), "{got:?}");
    }

    fn exec(id: u32, ppid: u32, pid: u32, exe: &str, args: &[&str]) -> String {
        let hex = |a: &&str| a.bytes().map(|b| format!("{b:02X}")).collect::<String>();
        let args: String = args.iter().enumerate().map(|(i, a)| format!(" a{i}={}", hex(a))).collect();
        format!(
            "type=SYSCALL msg=audit({id}.0:{id}): arch=c000003e syscall=59 success=yes ppid={ppid} pid={pid} auid=1000 uid=1000 euid=1000 ses=3 exe=\"{exe}\"\ntype=EXECVE msg=audit({id}.0:{id}): argc=1{args}\ntype=CWD msg=audit({id}.0:{id}): cwd=\"/home/alex\"\n"
        )
    }

    #[test]
    fn only_what_someone_typed() {
        let text = [
            exec(1, 9, 10, "/usr/bin/bash", &["-bash"]),
            exec(2, 10, 11, "/usr/bin/bash", &["bash", "./backup.sh"]),
            exec(3, 11, 12, "/usr/bin/tar", &["tar", "c", "/srv"]),
            exec(4, 10, 13, "/usr/bin/ls", &["ls", "-la"]),
            // Heißt nur wie ein harmloses Programm
            exec(5, 10, 14, "/home/alex/ls", &["ls"]),
            exec(6, 10, 15, "/usr/bin/bash", &["bash"]),
            exec(7, 15, 16, "/usr/bin/mysql", &["mysql", "-uroot", "-pgeheim", "--token=abc"]),
            // Was hinter einer erlaubten Abfrage hängt, bleibt sichtbar
            exec(8, 10, 17, "/usr/bin/bash", &["bash", "-c", &format!("{CHECK_COMMAND}; rm x")]),
        ]
        .concat();
        let got: Vec<String> = run(&text).iter().map(|l| l.rsplit(" | ").next().unwrap().to_string()).collect();
        assert_eq!(got[..4], ["Befehl: bash ./backup.sh", "Befehl: ls", "Befehl: bash", "Befehl: mysql -uroot -p*** --token=***"], "{got:?}");
        assert!(got[4].contains("rm x"), "{got:?}");
    }

    #[test]
    fn nobody_hides_behind_a_name_or_an_odd_shell() {
        let login = exec(1, 9, 10, "/usr/bin/bash", &["-bash"]);
        let one = |exe: &str, args: &[&str]| run(&(login.clone() + &exec(2, 10, 11, exe, args)));
        for name in ["ls", "bash", "sudo", "sleep"] {
            let got = one("/usr/bin/curl", &[name, "http://x"]);
            assert!(got.len() == 1 && got[0].contains("[/usr/bin/curl]"), "{name}: {got:?}");
        }
        // Auch ohne Shell davor, z. B. aus einer Klammer heraus
        assert_eq!(run(&exec(5, 77, 78, "/usr/bin/curl", &["bash"])).len(), 1);
        for (exe, args) in [
            ("/usr/bin/bash", &["bash", "--rcfile", "/tmp/x"][..]),
            ("/usr/bin/bash", &["bash", "-rcfile", ".bashrc"]),
            ("/usr/bin/bash", &["bash", "--init-file", "x", "-i"]),
            ("/usr/bin/tcsh", &["tcsh"]),
            ("/usr/bin/busybox", &["busybox", "sh"]),
            ("/home/alex/meins", &["./meins"]),
            ("/usr/bin/vim.basic", &["vi", "a.txt"]),
            ("/usr/bin/python3.13", &["python3"]),
        ] {
            let got = run(&(login.clone() + &exec(2, 10, 11, exe, args) + &exec(3, 11, 12, "/usr/bin/rm", &["rm", "geheim"])));
            assert!(got.len() == 2 && got[1].contains("rm geheim"), "{exe}: {got:?}");
        }
        // Als Shell der Anmeldung
        let got = run(&(exec(1, 9, 10, "/usr/bin/tcsh", &["-tcsh"]) + &exec(2, 10, 11, "/usr/bin/rm", &["rm", "x"])));
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(run(&exec(1, 9, 10, "/usr/bin/bash", &["bash", "-c", "/usr/bin/true; echo x > /sftp-server"])).len(), 1);
    }

    #[test]
    fn numbers_start_over_after_a_restart() {
        let a = exec(7, 1, 20, "/usr/bin/rm", &["rm", "vorher"]);
        let b = exec(7, 1, 30, "/usr/bin/rm", &["rm", "nachher"]).replace("audit(7.0:", "audit(900.0:");
        assert_eq!(run(&(a + &b)).iter().map(|l| l.rsplit(' ').next().unwrap().to_string()).collect::<Vec<_>>(), ["vorher", "nachher"]);
    }

    #[test]
    fn a_program_that_writes_all_day_stays_short() {
        let mut t = Trail::default();
        let mut lines = 0;
        for i in 0..2880u32 {
            let time = 1000 + i * 30;
            let l = format!("type=SYSCALL msg=audit({time}.0:{i}): arch=c000003e syscall=257 success=yes a0=ffffff9c a2=241 ppid=1 pid=7 auid=1000 uid=1000 euid=1000 ses=4 exe=\"/usr/bin/java\"\ntype=PATH msg=audit({time}.0:{i}): item=0 name=\"/srv/welt/{i}\" nametype=CREATE\n");
            t.feed(l.lines(), &Users);
            lines += t.take(Some(f64::from(time) + 5.), false).len();
        }
        assert!((20..=35).contains(&lines), "{lines}");
        assert!(t.idle());
    }

    #[test]
    fn loops_do_not_flood() {
        let text: String = (0..50).map(|i| exec(100 + i, 500 + i, 700 + i, "/usr/bin/make", &["make"])).collect();
        assert_eq!(run(&text).len(), 1);
        let typed = exec(1, 9, 10, "/usr/bin/bash", &["-bash"]) + &exec(2, 10, 11, "/usr/bin/make", &["make"]) + &exec(3, 10, 12, "/usr/bin/make", &["make"]);
        assert_eq!(run(&typed).len(), 2);
    }

    #[test]
    fn transfers_by_scp_and_rsync() {
        let p = |l: &str| transfer_paths(l, "/home/alex");
        assert_eq!(p("scp -r -f a b.txt"), Some((true, vec!["/home/alex/a b.txt".into()])));
        assert_eq!(p("rsync --server --sender -logDtpre.iLsfxCIvu . /srv/x y"), Some((true, vec!["/srv/x".into(), "/home/alex/y".into()])));
        assert_eq!(p("rsync --server -logDtpre.iLsfxCIvu . w/"), Some((false, vec!["/home/alex/w".into()])));
        assert_eq!(p("scp -f a; rm b"), None);
        assert_eq!(p("rm -f a"), None);
    }

    #[test]
    fn mass_actions_become_one_line() {
        let text: String = (1..=300)
            .map(|i| {
                let t = 100. + f64::from(i) / 1000.;
                format!(
                    "type=SYSCALL msg=audit({t}:{i}): arch=c000003e syscall=87 success=yes a0=0 ppid=1 pid=7 auid=1001 uid=1001 euid=1001 ses=4 exe=\"/usr/lib/openssh/sftp-server\"\ntype=CWD msg=audit({t}:{i}): cwd=\"/\"\ntype=PATH msg=audit({t}:{i}): item=1 name=\"/srv/{i}\" nametype=DELETE\n"
                )
            })
            .collect();
        let got = run(&text);
        assert_eq!(got.len(), 1);
        assert!(got[0].starts_with("File | gast | SFTP | Löschen: /srv/1, /srv/2"), "{got:?}");
        assert!(got[0].contains("295"), "{got:?}");
    }

    #[test]
    fn ending_someone_elses_process() {
        let kill = |id: u32, oses: u32| {
            format!("type=SYSCALL msg=audit({id}.0:{id}): arch=c000003e syscall=62 success=yes a0=1213 a1=9 ppid=1 pid=2 auid=0 uid=0 euid=0 ses=52 exe=\"/usr/bin/bash\"\ntype=OBJ_PID msg=audit({id}.0:{id}): opid=4627 oauid=1000 ouid=1000 oses={oses} ocomm=\"sleep\"\n")
        };
        assert_eq!(run(&(kill(1, 48) + &kill(2, 52))), ["Service | root |  | Prozess sleep (4627) beenden (sofort)"]);
    }

    #[test]
    fn rsync_and_many_renames_stay_short() {
        let mv = |id: u32, exe: &str, from: &str, to: &str| {
            format!("type=SYSCALL msg=audit(9.0:{id}): arch=c000003e syscall=82 success=yes a0=0 ppid=1 pid=7 auid=1001 uid=1001 euid=1001 ses=4 exe=\"{exe}\"\ntype=CWD msg=audit(9.0:{id}): cwd=\"/srv\"\ntype=PATH msg=audit(9.0:{id}): item=2 name=\"{from}\" nametype=DELETE\ntype=PATH msg=audit(9.0:{id}): item=3 name=\"{to}\" nametype=CREATE\n")
        };
        assert_eq!(run(&(mv(1, "/usr/bin/rsync", ".a.txt.Ab12Cd", "a.txt") + &mv(2, "/usr/bin/rsync", ".b.x3YZ99", "b"))), ["File | gast |  | Hochladen: /srv/a.txt, /srv/b"]);
        assert_eq!(run(&(mv(1, "/usr/bin/mv", "a", "b") + &mv(2, "/usr/bin/mv", "c", "d"))), ["File | gast |  | Umbenennen: /srv/a → /srv/b, /srv/c → /srv/d (mv)"]);
    }

    #[test]
    fn broken_lines_do_no_harm() {
        for l in ["", "type=", "type=SYSCALL msg=audit(", "type=SYSCALL msg=audit(1.0:1): arch=c000003e syscall=59 auid=", "type=EXECVE msg=audit(1.0:1): a99999999999=61 a[0=\"", "type=PATH msg=audit(1.0:1): name=\"ä"] {
            assert!(run(l).is_empty());
        }
    }

    /// Zum Ansehen: RUSTRACK_TRAIL=/pfad/audit.log unit trail::tests::dump --ignored --nocapture
    #[test]
    #[ignore]
    fn dump() {
        let text = std::fs::read_to_string(std::env::var("RUSTRACK_TRAIL").unwrap()).unwrap();
        run(&text).iter().for_each(|l| println!("{l}"));
    }
}
