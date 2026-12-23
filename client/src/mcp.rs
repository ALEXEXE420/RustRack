//! MCP-Server für KI-Assistenten.
//!
//! Der Assistent startet `RustRack --mcp`. Dieser kleine Prozess reicht nur weiter: an das offene RustRack-Fenster, über einen
//! Kanal, den nur derselbe Benutzer erreicht. Die Anmeldungen bleiben so im Fenster, der Assistent sieht nie ein Passwort. Er hat
//! genau die Rechte des angemeldeten Accounts, und alles, was etwas verändert, muss der Nutzer im Fenster erlauben.

use crate::format;
use crate::lang::t;
use crate::link::{Link, RUNTIME};
use crate::sftp;
use rustrack_shared::protocol::FileAction;
use crate::tf;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use rustrack_shared::services::Action;
use rustrack_shared::{Op, Reply, SignalKind};
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const ANSWER_TIME: Duration = Duration::from_secs(120);
const MAX_TEXT: usize = 100_000;

/// Frage an den Nutzer
pub struct Question {
    pub text: String,
    pub answer: oneshot::Sender<bool>,
}

/// Verbundene Server nach Anzeigenamen; das Fenster hält sie aktuell.
pub static SERVERS: LazyLock<Mutex<BTreeMap<String, Link>>> = LazyLock::new(Mutex::default);

#[derive(Clone)]
pub struct Mcp {
    ask: UnboundedSender<Question>,
    /// Der Assistent hat die Verbindung beendet.
    gone: CancellationToken,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ServerArg {
    #[schemars(description = "Name des Servers aus server_auflisten")]
    server: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct KillArg {
    server: String,
    pid: u32,
    #[schemars(description = "true = sofort beenden (SIGKILL), sonst darf der Prozess aufräumen")]
    #[serde(default)]
    sofort: bool,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct UnitArg {
    server: String,
    #[schemars(description = "voller Name des Dienstes, z. B. nginx.service")]
    dienst: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct UnitActionArg {
    server: String,
    dienst: String,
    #[schemars(description = "start, stop, restart, enable (Autostart an) oder disable (Autostart aus)")]
    aktion: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct PathArg {
    server: String,
    #[schemars(description = "vollständiger Pfad auf dem Server")]
    pfad: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct WriteArg {
    server: String,
    pfad: String,
    inhalt: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CommandArg {
    server: String,
    befehl: String,
}

type Out = Result<String, String>;

fn link(name: &str) -> Result<Link, String> {
    let all = SERVERS.lock().unwrap();
    all.get(name).cloned().ok_or_else(|| {
        let known = all.keys().cloned().collect::<Vec<_>>().join(", ");
        format!("„{name}“ ist nicht verbunden. Verbunden: {}", if known.is_empty() { "kein Server" } else { &known })
    })
}

/// Text für die Rückfrage: Steuerzeichen und Richtungswechsel könnten dort etwas anderes vortäuschen.
fn visible(s: &str, max: usize) -> String {
    let hidden = |c: char| c.is_control() && c != '\n' || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
    let mut out: String = s.chars().take(max).map(|c| if hidden(c) { '\u{fffd}' } else { c }).collect();
    let rest = s.chars().count().saturating_sub(max);
    if rest > 0 {
        out += &tf!(" … (noch {} Zeichen, hier nicht sichtbar)", rest);
    }
    out
}

impl Mcp {
    async fn confirm(&self, stop: &CancellationToken, text: String) -> Result<(), String> {
        let (answer, rx) = oneshot::channel();
        let _ = self.ask.unbounded_send(Question { text, answer });
        // Ist niemand mehr da, der auf das Ergebnis wartet, darf auch ein spätes „Erlauben“ nichts mehr auslösen
        tokio::select! {
            biased;
            _ = stop.cancelled() => Err("abgebrochen".into()),
            _ = self.gone.cancelled() => Err("Verbindung beendet".into()),
            r = rx => if r == Ok(true) { Ok(()) } else { Err("Der Nutzer hat das abgelehnt.".into()) },
            _ = tokio::time::sleep(ANSWER_TIME) => Err("Der Nutzer hat nicht rechtzeitig geantwortet. Es wurde nichts ausgeführt.".into()),
        }
    }
}

fn done(r: Result<Reply, String>) -> Out {
    r.map(|r| if let Reply::Text(t) = r { t } else { "Erledigt.".into() })
}

#[tool_router]
impl Mcp {
    pub fn new(ask: UnboundedSender<Question>) -> Mcp {
        Mcp { ask, gone: CancellationToken::new() }
    }

    #[tool(description = "Listet die in RustRack verbundenen Linux-Server mit Auslastung", annotations(read_only_hint = true))]
    async fn server_auflisten(&self) -> Out {
        let all = SERVERS.lock().unwrap().clone();
        if all.is_empty() {
            return Ok("Kein Server verbunden. Der Nutzer muss sich im RustRack-Fenster mit einem Server verbinden.".into());
        }
        let line = |(name, l): (&String, &Link)| {
            let t = l.target();
            let how = l.agent().map_or("ohne Agent".to_string(), |a| format!("{}, Rolle {}", a.os, a.role.label()));
            let load = l.last().map_or(String::new(), |s| {
                format!(" · CPU {} · RAM {} von {}", format::pct(s.cpu_pct), format::bytes(s.mem_used), format::bytes(s.mem_total))
            });
            format!("{name}: {}@{} ({how}){load}", t.user, t.host)
        };
        Ok(all.iter().map(line).collect::<Vec<_>>().join("\n"))
    }

    #[tool(description = "Zeigt die Prozesse eines Servers mit den meisten CPU- und RAM-Werten", annotations(read_only_hint = true))]
    async fn prozesse(&self, Parameters(a): Parameters<ServerArg>) -> Out {
        let mut p = link(&a.server)?.last().ok_or("Noch keine Werte da.")?.procs;
        p.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct).then(b.mem_bytes.cmp(&a.mem_bytes)));
        let rows = p.iter().take(100).map(|p| format!("{}\t{}\t{}\t{}\t{}\t{}", p.pid, p.user, format::pct(p.cpu_pct), format::bytes(p.mem_bytes), p.name, p.command));
        Ok(format!("PID\tUser\tCPU\tRAM\tName\tBefehl\n{}", rows.collect::<Vec<_>>().join("\n")))
    }

    #[tool(description = "Beendet einen Prozess. Der Nutzer muss das bestätigen.", annotations(destructive_hint = true))]
    async fn prozess_beenden(&self, stop: CancellationToken, Parameters(a): Parameters<KillArg>) -> Out {
        let l = link(&a.server)?;
        let p = l.last().and_then(|s| s.procs.into_iter().find(|p| p.pid == a.pid)).ok_or("Diesen Prozess gibt es nicht.")?;
        let how = if a.sofort { "sofort beenden" } else { "beenden" };
        self.confirm(&stop, tf!("{}: Prozess „{}“ (PID {}, User {}) {}", a.server, visible(&p.name, 60), p.pid, p.user, t(how))).await?;
        let signal = if a.sofort { SignalKind::Kill } else { SignalKind::Terminate };
        done(l.ask(Op::Signal { pid: p.pid, start: p.start, signal }).await)
    }

    #[tool(description = "Listet die systemd-Dienste eines Servers", annotations(read_only_hint = true))]
    async fn dienste(&self, Parameters(a): Parameters<ServerArg>) -> Out {
        match link(&a.server)?.ask(Op::Services).await? {
            Reply::Services(v) => {
                let rows = v.iter().map(|s| format!("{}\t{}\t{}\t{}", s.unit, s.active, s.file_state, s.description));
                Ok(format!("Dienst\tStatus\tAutostart\tBeschreibung\n{}", rows.collect::<Vec<_>>().join("\n")))
            }
            _ => Err("unerwartete Antwort".into()),
        }
    }

    #[tool(description = "Zeigt die letzten Protokollzeilen eines Dienstes", annotations(read_only_hint = true))]
    async fn dienst_protokoll(&self, Parameters(a): Parameters<UnitArg>) -> Out {
        done(link(&a.server)?.ask(Op::Logs { unit: a.dienst }).await)
    }

    #[tool(description = "Startet, stoppt oder startet einen Dienst neu, oder ändert seinen Autostart. Der Nutzer muss das bestätigen.", annotations(destructive_hint = true))]
    async fn dienst_steuern(&self, stop: CancellationToken, Parameters(a): Parameters<UnitActionArg>) -> Out {
        let (action, text) = match a.aktion.as_str() {
            "start" => (Action::Start, "starten"),
            "stop" => (Action::Stop, "stoppen"),
            "restart" => (Action::Restart, "neu starten"),
            "enable" => (Action::Enable, "in den Autostart aufnehmen"),
            "disable" => (Action::Disable, "aus dem Autostart nehmen"),
            _ => return Err("aktion muss start, stop, restart, enable oder disable sein".into()),
        };
        let l = link(&a.server)?;
        self.confirm(&stop, tf!("{}: Dienst „{}“ {}", a.server, visible(&a.dienst, 200), t(text))).await?;
        done(l.ask(Op::ServiceAction { unit: a.dienst, action }).await)
    }

    #[tool(description = "Listet einen Ordner auf dem Server", annotations(read_only_hint = true))]
    async fn ordner_auflisten(&self, Parameters(a): Parameters<PathArg>) -> Out {
        let l = link(&a.server)?;
        let r = async { sftp::list(&*l.sftp().await?, &a.pfad).await };
        let (path, v) = r.await.map_err(|e| format!("{e:#}"))?;
        let rows = v.iter().take(1000).map(|e| format!("{}\t{}\t{}{}", format::mode(e.mode), e.size, e.name, if e.dir { "/" } else { "" }));
        Ok(format!("{path}\n{}", rows.collect::<Vec<_>>().join("\n")))
    }

    #[tool(description = "Liest eine Textdatei vom Server (höchstens 100 000 Bytes)", annotations(read_only_hint = true))]
    async fn datei_lesen(&self, Parameters(a): Parameters<PathArg>) -> Out {
        let l = link(&a.server)?;
        let r = async { sftp::read_text(&*l.sftp().await?, &a.pfad, MAX_TEXT as u64).await };
        l.logged(FileAction::Open, std::slice::from_ref(&a.pfad), None, r).await.map_err(|e| format!("{e:#}"))
    }

    #[tool(description = "Schreibt eine Textdatei auf den Server und ersetzt ihren bisherigen Inhalt. Der Nutzer muss das bestätigen.", annotations(destructive_hint = true))]
    async fn datei_schreiben(&self, stop: CancellationToken, Parameters(a): Parameters<WriteArg>) -> Out {
        let l = link(&a.server)?;
        let text = tf!("{}: Datei „{}“ schreiben ({} Zeichen):\n{}", a.server, visible(&a.pfad, 300), a.inhalt.chars().count(), visible(&a.inhalt, 600));
        self.confirm(&stop, text).await?;
        let r = async {
            use tokio::io::AsyncWriteExt;
            let mut f = l.sftp().await?.create(a.pfad.as_str()).await?;
            f.write_all(a.inhalt.as_bytes()).await?;
            f.shutdown().await?;
            anyhow::Ok("Gespeichert.".to_string())
        };
        l.logged(FileAction::Edit, std::slice::from_ref(&a.pfad), None, r).await.map_err(|e| format!("{e:#}"))
    }

    #[tool(description = "Löscht eine Datei oder einen Ordner mit allem darin. Der Nutzer muss das bestätigen.", annotations(destructive_hint = true))]
    async fn datei_loeschen(&self, stop: CancellationToken, Parameters(a): Parameters<PathArg>) -> Out {
        let l = link(&a.server)?;
        self.confirm(&stop, tf!("{}: „{}“ endgültig löschen, bei einem Ordner samt Inhalt", a.server, visible(&a.pfad, 300))).await?;
        let r = async { sftp::delete(&*l.sftp().await?, &a.pfad).await };
        l.logged(FileAction::Delete, std::slice::from_ref(&a.pfad), None, r).await.map(|()| "Gelöscht.".into()).map_err(|e| format!("{e:#}"))
    }

    #[tool(description = "Führt einen Shell-Befehl als der angemeldete Linux-User aus. Der Nutzer muss jeden Befehl bestätigen.", annotations(destructive_hint = true))]
    async fn befehl_ausfuehren(&self, stop: CancellationToken, Parameters(a): Parameters<CommandArg>) -> Out {
        let l = link(&a.server)?;
        self.confirm(&stop, tf!("{}: Befehl ausführen:\n{}", a.server, visible(&a.befehl, 1500))).await?;
        match tokio::time::timeout(Duration::from_secs(120), l.run(&a.befehl, MAX_TEXT)).await {
            Ok(r) => r.map_err(|e| format!("{e:#}")),
            Err(_) => Err("Der Befehl lief länger als zwei Minuten, die Verbindung zu ihm wurde getrennt.".into()),
        }
    }
}

#[tool_handler]
impl ServerHandler for Mcp {
    fn get_info(&self) -> ServerConfig {
        let me = Implementation::new("RustRack", env!("CARGO_PKG_VERSION"));
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(me).with_instructions(
            "Verwaltet Linux-Server über das RustRack-Fenster des Nutzers. Zuerst server_auflisten aufrufen. Aktionen, die etwas \
             verändern, muss der Nutzer im Fenster erlauben; bei einer Ablehnung nicht erneut versuchen.",
        )
    }
}

/// Nimmt Assistenten an, solange der Griff lebt.
pub struct Serving(tokio::task::JoinHandle<()>);

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Liest weiter und meldet das Ende sofort; rmcp selbst lässt laufende Anfragen danach noch eine Weile offen.
struct UntilEnd<R>(R, CancellationToken);

impl<R: AsyncRead + Unpin> AsyncRead for UntilEnd<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.0).poll_read(cx, buf);
        if matches!(&r, Poll::Ready(Err(_))) || r.is_ready() && buf.filled().len() == before {
            self.1.cancel();
        }
        r
    }
}

async fn assistant(stream: impl AsyncRead + AsyncWrite + Send + 'static, ask: UnboundedSender<Question>) {
    let mcp = Mcp::new(ask);
    let (r, w) = tokio::io::split(stream);
    let r = UntilEnd(r, mcp.gone.clone());
    if let Ok(s) = mcp.serve((r, w)).await {
        let _ = s.waiting().await;
    }
}

pub fn serve() -> (Serving, UnboundedReceiver<Question>) {
    let (ask, questions) = unbounded();
    let task = RUNTIME.spawn(async move {
        // Endet die Aufgabe, enden damit auch alle offenen Verbindungen
        let mut open = tokio::task::JoinSet::new();
        loop {
            match channel::accept().await {
                Ok(s) => drop(open.spawn(assistant(s, ask.clone()))),
                Err(e) => {
                    eprintln!("MCP: {e}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
            while open.try_join_next().is_some() {}
        }
    });
    (Serving(task), questions)
}

#[cfg(windows)]
mod channel {
    use std::sync::Mutex;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    fn name() -> String {
        let user: String = std::env::var("USERNAME").unwrap_or_default().chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
        format!(r"\\.\pipe\rustrack-mcp-{user}{}", std::env::var("RUSTRACK_MCP_SUFFIX").unwrap_or_default())
    }

    static NEXT: Mutex<Option<NamedPipeServer>> = Mutex::new(None);

    fn create(first: bool) -> std::io::Result<NamedPipeServer> {
        // Die Vorgabe von Windows lässt andere Benutzer nur lesen. Zum Verbinden braucht es Schreibrecht, das haben nur derselbe
        // Benutzer und Administratoren. `first`: Niemand kann den Namen vorher besetzt haben.
        ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true).create(name())
    }

    pub async fn accept() -> std::io::Result<NamedPipeServer> {
        let ready = NEXT.lock().unwrap().take();
        let pipe = match ready {
            Some(p) => p,
            None => create(true)?,
        };
        pipe.connect().await?;
        *NEXT.lock().unwrap() = Some(create(false)?);
        Ok(pipe)
    }

    pub async fn connect() -> std::io::Result<NamedPipeClient> {
        ClientOptions::new().open(name())
    }
}

#[cfg(unix)]
mod channel {
    use std::path::PathBuf;
    use std::sync::Mutex;
    use tokio::net::{UnixListener, UnixStream};

    static LISTENER: Mutex<Option<std::sync::Arc<UnixListener>>> = Mutex::new(None);

    /// Im Laufzeit-Ordner des Benutzers, den sonst niemand betreten darf
    fn path() -> std::io::Result<PathBuf> {
        dirs::runtime_dir().map(|d| d.join("rustrack-mcp.sock")).ok_or_else(|| std::io::Error::other("kein Laufzeit-Ordner"))
    }

    pub async fn accept() -> std::io::Result<UnixStream> {
        let l = {
            let mut l = LISTENER.lock().unwrap();
            if l.is_none() {
                let p = path()?;
                let _ = std::fs::remove_file(&p);
                *l = Some(UnixListener::bind(p)?.into());
            }
            l.clone().expect("eben gesetzt")
        };
        Ok(l.accept().await?.0)
    }

    pub async fn connect() -> std::io::Result<UnixStream> {
        UnixStream::connect(path()?).await
    }
}

/// `RustRack --mcp`: verbindet Ein- und Ausgabe mit dem offenen Fenster.
pub fn relay() -> i32 {
    let r = RUNTIME.block_on(async {
        let pipe = channel::connect().await?;
        let (mut r, mut w) = tokio::io::split(pipe);
        let (mut stdin, mut stdout) = (tokio::io::stdin(), tokio::io::stdout());
        tokio::select! {
            r = tokio::io::copy(&mut stdin, &mut w) => r,
            r = tokio::io::copy(&mut r, &mut stdout) => r,
        }
    });
    match r {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("RustRack ist nicht offen, oder MCP ist dort unter Einstellungen ausgeschaltet. ({e})");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_hides_in_a_question() {
        assert_eq!(visible("rm -rf /tmp/x\nzweite Zeile", 100), "rm -rf /tmp/x\nzweite Zeile");
        assert_eq!(visible("a\u{202e}b\x1b[2J", 100), "a\u{fffd}b\u{fffd}[2J");
        assert!(visible(&"x".repeat(50), 10).contains("noch 40 Zeichen"));
    }

    #[tokio::test]
    async fn refusing_stops_the_action() {
        use futures::StreamExt;
        let (tx, mut rx) = unbounded();
        let (mcp, stop) = (Mcp::new(tx), CancellationToken::new());
        let user = async {
            let _ = rx.next().await.unwrap().answer.send(false);
        };
        let (r, ()) = tokio::join!(mcp.confirm(&stop, "Test".into()), user);
        assert!(r.unwrap_err().contains("abgelehnt"));
        assert!(link("gibt es nicht").is_err());
    }

    #[tokio::test]
    async fn a_question_dies_with_its_assistant() {
        use futures::StreamExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (tx, mut rx) = unbounded();
        let (mut me, server) = tokio::io::duplex(4096);
        tokio::spawn(assistant(server, tx.clone()));
        let hello = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
        me.write_all(format!("{hello}\n").as_bytes()).await.unwrap();
        assert!(me.read(&mut [0; 4096]).await.unwrap() > 0);
        // Getrennte Verbindung, gemeldet über das Ende des Datenstroms
        let mcp = Mcp::new(tx);
        let (gone, stop) = (mcp.gone.clone(), CancellationToken::new());
        let mut end = UntilEnd(tokio::io::empty(), gone);
        let leave = async {
            let mut q = rx.next().await.unwrap();
            assert!(!q.answer.is_closed());
            assert_eq!(end.read(&mut [0; 8]).await.unwrap(), 0);
            q.answer.closed().await;
        };
        let (r, ()) = tokio::join!(mcp.confirm(&stop, "Test".into()), leave);
        assert!(r.is_err());
        // Einzelne Anfrage zurückgezogen, Antwort kommt zu spät
        let mcp = Mcp::new(unbounded().0);
        stop.cancel();
        assert_eq!(mcp.confirm(&stop, "Test".into()).await.unwrap_err(), "abgebrochen");
    }
}
