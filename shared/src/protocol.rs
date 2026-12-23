//! Nachrichten zwischen Client und Agent: je Zeile ein JSON-Objekt. Jede Anfrage trägt eine Nummer, ihre Antwort dieselbe.

use crate::proc::Snapshot;
use crate::rights::{Account, Rights, Role};
use crate::services::{Action, Service, Spec};
use serde::{Deserialize, Serialize};
use std::io::Read;

/// Wird erhöht, sobald alte und neue Seite sich nicht mehr verstehen.
pub const PROTOCOL_VERSION: u32 = 3;
/// Längste Anfrage, die der Agent annimmt (schützt ihn vor endlosen Zeilen).
pub const MAX_REQUEST_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    /// SIGTERM: der Prozess darf aufräumen
    Terminate,
    /// SIGKILL: sofort
    Kill,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Hello { protocol: u32 },
    /// Ab jetzt regelmäßig einen Datenstand schicken.
    Watch { interval_ms: u64 },
    /// `start` ist die Startzeit aus der Anzeige: So trifft es nie einen fremden Prozess, der die PID inzwischen geerbt hat.
    Signal { pid: u32, start: u64, signal: SignalKind },
    Services,
    ServiceAction { unit: String, action: Action },
    Logs { unit: String },
    ServiceSpec { unit: String },
    SaveService { spec: Spec },
    DeleteService { unit: String },
    Accounts,
    SaveAccount { account: Account, password: Option<String> },
    /// `with_user`: auch den Linux-User samt Home-Ordner löschen
    DeleteAccount { name: String, with_user: bool },
    /// Die letzten Aktionen aller Accounts, nur für root
    Audit,
    /// Dasselbe gefiltert, auf dem Server durchsucht (ab Agent 0.7.0). Ohne `kind`: alles außer Befehlen.
    AuditSearch { kind: Option<AuditKind>, search: String },
    /// Ob der Server auch mitschreibt, was am Agent vorbei geschieht (ab Agent 0.7.0)
    Recording,
    SetRecording { on: bool },
    /// Dateien laufen über SFTP am Agent vorbei: Der Client meldet, was er damit gemacht hat (ab Agent 0.6.0).
    Report(FileReport),
    SudoFiles,
    SudoRun { path: String },
    ScreenStatus,
    /// Installiert die schlanke Oberfläche und den VNC-Server
    ScreenSetup,
    ScreenPower { on: bool },
    /// Danach gehört die Verbindung dem Bildschirm (RFB), keine weiteren JSON-Zeilen
    ScreenOpen,
    /// Danach gehört die Verbindung der Konsole dieses Dienstes: hin kommen Pakete (`console_frame`), zurück die rohe Ausgabe
    ConsoleOpen { unit: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileAction {
    Upload,
    Download,
    Open,
    Edit,
    Move,
    Rename,
    Copy,
    Delete,
    NewFolder,
    Extract,
}

impl FileAction {
    pub fn label(self) -> &'static str {
        match self {
            FileAction::Upload => "Hochladen",
            FileAction::Download => "Herunterladen",
            FileAction::Open => "Öffnen",
            FileAction::Edit => "Bearbeiten",
            FileAction::Move => "Verschieben",
            FileAction::Rename => "Umbenennen",
            FileAction::Copy => "Kopieren",
            FileAction::Delete => "Löschen",
            FileAction::NewFolder => "Neuer Ordner",
            FileAction::Extract => "Entpacken",
        }
    }
}

/// So viele Pfade nennt ein Eintrag im Protokoll, der Rest wird gezählt.
const REPORT_PATHS: usize = 5;
const REPORT_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileReport {
    pub action: FileAction,
    pub paths: Vec<String>,
    /// Pfade, die hier nicht mehr stehen
    pub more: usize,
    pub to: Option<String>,
    pub error: Option<String>,
}

/// Eine Zeile ohne Steuerzeichen; von zu langen Pfaden bleibt das Ende, dort steht der Dateiname.
fn tidy(s: &str) -> String {
    let c: Vec<char> = s.chars().map(|c| if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { '\u{fffd}' } else { c }).collect();
    if c.len() <= REPORT_CHARS { c.into_iter().collect() } else { std::iter::once('…').chain(c[c.len() - REPORT_CHARS + 1..].iter().copied()).collect() }
}

impl FileReport {
    /// Gekürzt, damit auch tausend markierte Dateien in eine Anfrage passen
    pub fn new(action: FileAction, paths: &[String], to: Option<&str>, error: Option<&str>) -> FileReport {
        FileReport {
            action,
            paths: paths.iter().take(REPORT_PATHS).map(|p| tidy(p)).collect(),
            more: paths.len().saturating_sub(REPORT_PATHS),
            to: to.map(tidy),
            error: error.map(tidy),
        }
    }

    /// Text fürs Protokoll. Der Agent traut der Meldung nicht und kürzt und säubert selbst noch einmal.
    pub fn text(&self) -> String {
        let r = FileReport::new(self.action, &self.paths, self.to.as_deref(), None);
        let more = self.more.saturating_add(r.more);
        let mut s = format!("{}: {}", r.action.label(), r.paths.join(", "));
        if more > 0 {
            s += &format!(" (+{more})");
        }
        if let Some(to) = r.to {
            s += &format!(" → {to}");
        }
        s
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub op: Op,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub version: String,
    pub protocol: u32,
    pub hostname: String,
    pub os: String,
    /// Linux-User, als der man am Agent angemeldet ist (vom Kernel bestätigt)
    pub user: String,
    pub uid: u32,
    pub role: Role,
    pub rights: Rights,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Sekunden seit 1970
    pub time: u64,
    pub user: String,
    pub action: String,
    /// `None` = ausgeführt, sonst der Grund der Ablehnung
    pub error: Option<String>,
    /// Auf welchem Weg, z. B. „SFTP · 203.0.113.5“
    #[serde(default)]
    pub via: String,
    #[serde(default)]
    pub kind: AuditKind,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    #[default]
    Other,
    File,
    /// Dienste und Prozesse
    Service,
    Login,
    Command,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    pub on: bool,
    /// Eingeschaltet, aber gerade fehlt etwas
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountList {
    pub accounts: Vec<Account>,
    /// Linux-User ohne RustRack-Account, die sich übernehmen lassen
    pub free_users: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenStatus {
    pub installed: bool,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Done,
    Hello(Box<AgentInfo>),
    Text(String),
    Services(Vec<Service>),
    Spec(Spec),
    Accounts(AccountList),
    Audit(Vec<AuditEntry>),
    Recording(Recording),
    Files(Vec<String>),
    Screen(ScreenStatus),
    /// `input`: darf Befehle eingeben, sonst nur zusehen
    Console { input: bool },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    Snapshot(Box<Snapshot>),
    Answer { id: u64, result: Result<Reply, String> },
}

pub const CONSOLE_DATA: u8 = 0;
/// Spalten und Zeilen, je zwei Bytes
pub const CONSOLE_SIZE: u8 = 1;

/// Paket an eine Konsole: Art, Länge (zwei Bytes), Inhalt
pub fn console_frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let len = u16::try_from(data.len()).expect("Konsolen-Pakete bleiben unter 64 KB");
    [&[kind][..], &len.to_be_bytes(), data].concat()
}

/// `None`, wenn die Gegenseite fertig ist.
pub fn read_console_frame(r: &mut impl Read) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0; 3];
    if r.read(&mut head[..1])? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut head[1..])?;
    let mut data = vec![0; u16::from_be_bytes([head[1], head[2]]).into()];
    r.read_exact(&mut data)?;
    Ok(Some((head[0], data)))
}

pub fn encode<T: Serialize>(v: &T) -> String {
    let mut s = serde_json::to_string(v).expect("Nachrichten sind immer als JSON darstellbar");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_reports_stay_short_and_on_one_line() {
        let r = FileReport::new(FileAction::Move, &["/a/x".into(), "/a/y".into()], Some("/b"), None);
        assert_eq!(r.text(), "Verschieben: /a/x, /a/y → /b");
        let many: Vec<String> = (0..1000).map(|i| format!("/{}/{i}.txt", "ä".repeat(4000))).collect();
        let r = FileReport::new(FileAction::Delete, &many, None, Some("nein"));
        assert!(r.text().ends_with("/4.txt (+995)"), "{}", r.text());
        assert!(encode(&Request { id: 1, op: Op::Report(r) }).len() < MAX_REQUEST_LINE);
        // Eine von Hand gebaute Meldung kann keine zweite Zeile vortäuschen und nichts verdrängen
        let fake = FileReport { action: FileAction::Open, paths: many.iter().map(|p| format!("a\nroot {p}")).collect(), more: usize::MAX, to: None, error: None };
        assert!(!fake.text().contains('\n') && fake.text().chars().count() < 2000);
    }

    #[test]
    fn messages_are_one_line_and_survive_the_trip() {
        for op in [Op::Services, Op::Signal { pid: 42, start: 99, signal: SignalKind::Kill }, Op::SudoRun { path: "/a\nb".into() }] {
            let r = Request { id: 7, op };
            let line = encode(&r);
            assert_eq!(line.matches('\n').count(), 1);
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), r);
        }
        for result in [Ok(Reply::Done), Ok(Reply::Text("zwei\nZeilen".into())), Err("nein".into())] {
            let a = Response::Answer { id: 1, result };
            let line = encode(&a);
            assert_eq!(line.matches('\n').count(), 1);
            assert_eq!(serde_json::from_str::<Response>(&line).unwrap(), a);
        }
    }
}
