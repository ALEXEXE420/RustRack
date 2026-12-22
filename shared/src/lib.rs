//! Gemeinsamer Code von Client und Agent: Nachrichten, Rechte, Dienste und die Auswertung von /proc.

pub mod proc;
pub mod protocol;
pub mod rights;
pub mod services;

pub use proc::{Proc, Raw, RawProc, Sampler, Snapshot};
pub use protocol::{AgentInfo, Op, PROTOCOL_VERSION, Reply, Request, Response, SignalKind};

/// Fester Ort des Agents auf dem Server.
pub const AGENT_PATH: &str = "/usr/local/bin/rustrack-agent";
/// Der Agent öffnet keinen Netzwerk-Port, nur diesen Unix-Socket. Der Client erreicht ihn durch die SSH-Verbindung.
pub const SOCKET_PATH: &str = "/run/rustrack/agent.sock";
pub const SERVICE_NAME: &str = "rustrack-agent.service";
/// Prüft vor dem Verbinden den Agent: 44 = fehlt, 45 = läuft nicht; sonst steht die Version in der Ausgabe.
/// Die eingeschränkte Login-Shell des Agents lässt genau diesen Text durch.
pub const CHECK_COMMAND: &str = "test -x /usr/local/bin/rustrack-agent || exit 44; /usr/local/bin/rustrack-agent version; systemctl is-active --quiet rustrack-agent.service || exit 45";
pub const BRIDGE_COMMAND: &str = "exec /usr/local/bin/rustrack-agent bridge";
/// Antwort, wenn man die Konsole eines gestoppten Dienstes öffnen will
pub const NOT_RUNNING: &str = "Der Dienst läuft nicht.";
/// Antwort, wenn der angemeldete Linux-User keinen (freien) RustRack-Account hat
pub const NO_ACCOUNT: &str = "Für diesen Linux-User gibt es keinen RustRack-Account, oder er ist gesperrt.";
