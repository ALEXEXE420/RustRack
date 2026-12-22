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
    Audit,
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
