//! MCP-Server für KI-Assistenten.
//!
//! Der Assistent startet `RustRack --mcp`. Dieser kleine Prozess reicht Aufrufe nur weiter: an das offene RustRack-Fenster, über einen
//! Kanal, den nur derselbe Benutzer erreicht. Die Anmeldungen bleiben so im Fenster, der Assistent sieht nie ein Passwort. Er hat
//! genau die Rechte des angemeldeten Accounts, und alles, was etwas verändert, muss der Nutzer im Fenster erlauben: jedes Mal oder
//! je Art der Aktion ein für alle Mal in den Einstellungen.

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
use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::{LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf, ReadHalf, WriteHalf};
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

/// Arten von Aktionen, die etwas verändern
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Command,
    Write,
    Delete,
    Service,
    Process,
}

/// Was der Nutzer in den Einstellungen ohne Nachfrage erlaubt hat; das Fenster hält es aktuell.
pub static FREE: Mutex<BTreeSet<Kind>> = Mutex::new(BTreeSet::new());

/// Ob dieser Prozess das Fenster ist und nicht nur vermittelt
static IN_WINDOW: Mutex<bool> = Mutex::new(false);

const CLOSED: &str = "RustRack ist nicht erreichbar. Bitte den Nutzer, das RustRack-Fenster zu öffnen, unter Einstellungen „Assistenten \
                      erlauben“ einzuschalten und sich mit einem Server zu verbinden. Danach denselben Aufruf noch einmal versuchen.";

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
    // Ohne „format: uint32“, das nicht jeder Anbieter kennt
    #[schemars(schema_with = "whole_number")]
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

fn whole_number(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "integer", "description": "PID aus prozesse"})
}

type Out = Result<String, String>;

fn link(name: &str) -> Result<Link, String> {
    let all = SERVERS.lock().unwrap();
    if !*IN_WINDOW.lock().unwrap() {
        return Err(CLOSED.into());
    }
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
    async fn confirm(&self, kind: Kind, stop: &CancellationToken, text: String) -> Result<(), String> {
        if FREE.lock().unwrap().contains(&kind) {
            return Ok(());
        }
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
        if !*IN_WINDOW.lock().unwrap() {
            return Err(CLOSED.into());
        }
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

    #[tool(description = "Beendet einen Prozess. RustRack fragt den Nutzer, wenn er das nicht freigegeben hat.", annotations(destructive_hint = true))]
    async fn prozess_beenden(&self, stop: CancellationToken, Parameters(a): Parameters<KillArg>) -> Out {
        let l = link(&a.server)?;
        let p = l.last().and_then(|s| s.procs.into_iter().find(|p| p.pid == a.pid)).ok_or("Diesen Prozess gibt es nicht.")?;
        let how = if a.sofort { "sofort beenden" } else { "beenden" };
        self.confirm(Kind::Process, &stop, tf!("{}: Prozess „{}“ (PID {}, User {}) {}", a.server, visible(&p.name, 60), p.pid, p.user, t(how))).await?;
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

    #[tool(description = "Startet, stoppt oder startet einen Dienst neu, oder ändert seinen Autostart. RustRack fragt den Nutzer, wenn er das nicht freigegeben hat.", annotations(destructive_hint = true))]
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
        self.confirm(Kind::Service, &stop, tf!("{}: Dienst „{}“ {}", a.server, visible(&a.dienst, 200), t(text))).await?;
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

    #[tool(description = "Schreibt eine Textdatei auf den Server und ersetzt ihren bisherigen Inhalt. RustRack fragt den Nutzer, wenn er das nicht freigegeben hat.", annotations(destructive_hint = true))]
    async fn datei_schreiben(&self, stop: CancellationToken, Parameters(a): Parameters<WriteArg>) -> Out {
        let l = link(&a.server)?;
        let text = tf!("{}: Datei „{}“ schreiben ({} Zeichen):\n{}", a.server, visible(&a.pfad, 300), a.inhalt.chars().count(), visible(&a.inhalt, 600));
        self.confirm(Kind::Write, &stop, text).await?;
        let r = async {
            let mut f = l.sftp().await?.create(a.pfad.as_str()).await?;
            f.write_all(a.inhalt.as_bytes()).await?;
            f.shutdown().await?;
            anyhow::Ok("Gespeichert.".to_string())
        };
        l.logged(FileAction::Edit, std::slice::from_ref(&a.pfad), None, r).await.map_err(|e| format!("{e:#}"))
    }

    #[tool(description = "Löscht eine Datei oder einen Ordner mit allem darin. RustRack fragt den Nutzer, wenn er das nicht freigegeben hat.", annotations(destructive_hint = true))]
    async fn datei_loeschen(&self, stop: CancellationToken, Parameters(a): Parameters<PathArg>) -> Out {
        let l = link(&a.server)?;
        self.confirm(Kind::Delete, &stop, tf!("{}: „{}“ endgültig löschen, bei einem Ordner samt Inhalt", a.server, visible(&a.pfad, 300))).await?;
        let r = async { sftp::delete(&*l.sftp().await?, &a.pfad).await };
        l.logged(FileAction::Delete, std::slice::from_ref(&a.pfad), None, r).await.map(|()| "Gelöscht.".into()).map_err(|e| format!("{e:#}"))
    }

    #[tool(description = "Führt einen Shell-Befehl als der angemeldete Linux-User aus. RustRack fragt den Nutzer, wenn er das nicht freigegeben hat.", annotations(destructive_hint = true))]
    async fn befehl_ausfuehren(&self, stop: CancellationToken, Parameters(a): Parameters<CommandArg>) -> Out {
        let l = link(&a.server)?;
        self.confirm(Kind::Command, &stop, tf!("{}: Befehl ausführen:\n{}", a.server, visible(&a.befehl, 1500))).await?;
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
             verändern, muss der Nutzer im Fenster erlauben, wenn er sie nicht in den Einstellungen freigegeben hat; bei einer \
             Ablehnung nicht erneut versuchen.",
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
    *IN_WINDOW.lock().unwrap() = true;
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

/// `RUSTRACK_MCP_SUFFIX` trennt ein Testprogramm vom echten.
#[cfg(windows)]
pub fn pipe_name(what: &str) -> String {
    let user: String = std::env::var("USERNAME").unwrap_or_default().chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
    format!(r"\\.\pipe\rustrack-{what}-{user}{}", std::env::var("RUSTRACK_MCP_SUFFIX").unwrap_or_default())
}

#[cfg(windows)]
mod channel {
    use std::sync::Mutex;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    fn name() -> String {
        super::pipe_name("mcp")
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
        // Zwischen zwei Assistenten ist kurz kein Platz frei (ERROR_PIPE_BUSY)
        for _ in 0..20 {
            match ClientOptions::new().open(name()) {
                Err(e) if e.raw_os_error() == Some(231) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                r => return r,
            }
        }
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

/// Kennung der eigenen Begrüßung am Fenster; deren Antwort geht den Assistenten nichts an.
const HELLO: &str = "rustrack-hello";

/// Verbindung zum Fenster samt der Anfragen, die dort noch offen sind
struct WindowEnd<S> {
    lines: tokio::io::Lines<BufReader<ReadHalf<S>>>,
    write: WriteHalf<S>,
    open: Vec<Value>,
}

async fn send(w: &mut (impl AsyncWrite + Unpin), line: &str) -> std::io::Result<()> {
    w.write_all(format!("{line}\n").as_bytes()).await?;
    w.flush().await
}

/// Vermittelt zwischen Assistent und Fenster. Begrüßung und Liste der Werkzeuge beantwortet dieser Prozess selbst: Assistenten
/// fragen nur beim eigenen Start danach, und dann ist RustRack oft noch zu. Erst ein Aufruf braucht das Fenster; es darf
/// zwischendurch auch neu starten. Endet der Assistent, endet diese Funktion und mit ihr die Verbindung, also auch jede Rückfrage.
async fn mediate<S, F>(input: impl AsyncRead + Unpin, mut output: impl AsyncWrite + Unpin, connect: impl Fn() -> F) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
    F: Future<Output = std::io::Result<S>>,
{
    let (near, far) = tokio::io::duplex(1 << 20);
    // In diesem Prozess ist nie ein Server verbunden; dieser Teil kann also nichts ausführen
    tokio::spawn(assistant(far, unbounded().0));
    let (r, mut local_in) = tokio::io::split(near);
    let mut local_out = BufReader::new(r).lines();
    let mut input = BufReader::new(input).lines();
    let mut window: Option<WindowEnd<S>> = None;
    let mut hello: Option<Value> = None;
    loop {
        tokio::select! {
            line = input.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                let msg: Value = serde_json::from_str(&line).unwrap_or_default();
                match msg["method"].as_str() {
                    Some("initialize") => hello = Some(msg),
                    Some("notifications/cancelled") => if let Some(w) = &mut window {
                        // Auf Zurückgezogenes erwartet niemand mehr eine Antwort
                        w.open.retain(|o| *o != msg["params"]["requestId"]);
                        let _ = send(&mut w.write, &line).await;
                    },
                    Some("tools/call") => {
                        // Eine alte Verbindung kann unbemerkt tot sein, dann hilft der zweite Versuch
                        let mut sent = false;
                        for _ in 0..2 {
                            if window.is_none() && let Ok(s) = connect().await {
                                let (r, w) = tokio::io::split(s);
                                window = greet(WindowEnd { lines: BufReader::new(r).lines(), write: w, open: vec![] }, hello.clone()).await.ok();
                            }
                            let Some(w) = &mut window else { break };
                            if send(&mut w.write, &line).await.is_ok() {
                                w.open.push(msg["id"].clone());
                                sent = true;
                                break;
                            }
                            lost(window.take(), &mut output).await?;
                        }
                        if sent {
                            continue;
                        }
                    }
                    _ => {}
                }
                send(&mut local_in, &line).await?;
            }
            line = local_out.next_line() => match line? {
                Some(l) => send(&mut output, &l).await?,
                None => return Ok(()),
            },
            line = async { window.as_mut().expect("eben geprüft").lines.next_line().await }, if window.is_some() => match line {
                Ok(Some(l)) => {
                    let id = serde_json::from_str::<Value>(&l).map(|m| m["id"].clone()).unwrap_or_default();
                    if id != HELLO {
                        if let Some(w) = &mut window {
                            w.open.retain(|o| *o != id);
                        }
                        send(&mut output, &l).await?;
                    }
                }
                _ => lost(window.take(), &mut output).await?,
            }
        }
    }
}

/// Stellt sich dem Fenster so vor, wie es der Assistent hier getan hat.
async fn greet<S: AsyncRead + AsyncWrite>(mut w: WindowEnd<S>, hello: Option<Value>) -> std::io::Result<WindowEnd<S>> {
    if let Some(mut h) = hello {
        h["id"] = HELLO.into();
        send(&mut w.write, &h.to_string()).await?;
        send(&mut w.write, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await?;
    }
    Ok(w)
}

/// Das Fenster ist weg: Offene Anfragen bekommen noch eine Antwort, sonst wartet der Assistent vergeblich.
async fn lost<S>(window: Option<WindowEnd<S>>, output: &mut (impl AsyncWrite + Unpin)) -> std::io::Result<()> {
    for id in window.into_iter().flat_map(|w| w.open) {
        let text = "RustRack wurde währenddessen geschlossen, oder der Zugriff wurde ausgeschaltet. Ob die Aktion noch ausgeführt wurde, ist offen.";
        send(output, &serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": text}}).to_string()).await?;
    }
    Ok(())
}

/// `RustRack --mcp`: So startet ein Assistent RustRack. Ein- und Ausgabe sprechen MCP, die Arbeit macht das offene Fenster.
pub fn relay() -> i32 {
    match RUNTIME.block_on(mediate(tokio::io::stdin(), tokio::io::stdout(), channel::connect)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("RustRack MCP: {e}");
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
        let (r, ()) = tokio::join!(mcp.confirm(Kind::Command, &stop, "Test".into()), user);
        assert!(r.unwrap_err().contains("abgelehnt"));
        assert!(link("gibt es nicht").is_err());
    }

    /// Nimmt eine Art, die kein anderer Test benutzt: `FREE` gilt für alle, die gleichzeitig laufen.
    #[tokio::test]
    async fn only_what_the_user_freed_goes_without_a_question() {
        let (tx, mut rx) = unbounded();
        let (mcp, stop) = (Mcp::new(tx), CancellationToken::new());
        FREE.lock().unwrap().insert(Kind::Service);
        assert!(mcp.confirm(Kind::Service, &stop, "frei".into()).await.is_ok());
        assert!(rx.try_recv().is_err(), "es kam trotzdem eine Frage");
        FREE.lock().unwrap().remove(&Kind::Service);
        for kind in [Kind::Service, Kind::Delete] {
            let user = async {
                use futures::StreamExt;
                let _ = rx.next().await.unwrap().answer.send(false);
            };
            let (r, ()) = tokio::join!(mcp.confirm(kind, &stop, "gefragt".into()), user);
            assert!(r.is_err());
        }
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
        let (r, ()) = tokio::join!(mcp.confirm(Kind::Command, &stop, "Test".into()), leave);
        assert!(r.is_err());
        // Einzelne Anfrage zurückgezogen, Antwort kommt zu spät
        let mcp = Mcp::new(unbounded().0);
        stop.cancel();
        assert_eq!(mcp.confirm(Kind::Command, &stop, "Test".into()).await.unwrap_err(), "abgebrochen");
    }

    #[tokio::test]
    async fn tools_are_there_without_a_window_and_work_once_it_opens() {
        use tokio::io::{AsyncBufReadExt, DuplexStream};
        use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
        use tokio::time::timeout;
        // Fenster, die der Reihe nach aufgehen; keins da heißt: RustRack ist zu
        let (open, windows) = unbounded_channel::<DuplexStream>();
        let windows: std::rc::Rc<tokio::sync::Mutex<UnboundedReceiver<_>>> = std::rc::Rc::new(windows.into());
        let connect = move || {
            let w = windows.clone();
            async move { w.lock().await.try_recv().map_err(std::io::Error::other) }
        };
        let (me, other) = tokio::io::duplex(1 << 16);
        let (r, w) = tokio::io::split(other);
        let talk = async move {
            let (r, mut w) = tokio::io::split(me);
            let mut r = BufReader::new(r).lines();
            macro_rules! say { ($($l:tt)*) => { send(&mut w, &serde_json::json!($($l)*).to_string()).await.unwrap() } }
            macro_rules! hear { () => { serde_json::from_str::<Value>(&timeout(Duration::from_secs(5), r.next_line()).await.unwrap().unwrap().unwrap()).unwrap() } }
            say!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}});
            assert_eq!(hear!()["result"]["serverInfo"]["name"], "RustRack");
            say!({"jsonrpc":"2.0","method":"notifications/initialized"});
            say!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
            let tools = hear!()["result"]["tools"].as_array().unwrap().clone();
            assert_eq!(tools.len(), 11);
            for t in &tools {
                assert!(t["inputSchema"]["type"] == "object" && !t.to_string().contains("uint32"), "{t}");
            }
            let call = |id: u32| serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"server_auflisten","arguments":{}}});
            send(&mut w, &call(2).to_string()).await.unwrap();
            let a = hear!();
            assert!(a["result"]["isError"] == true && a.to_string().contains("nicht erreichbar"), "{a}");
            for round in 0..2 {
                // Fenster geht auf und bekommt Begrüßung und Aufruf, sonst nichts
                let (window, far) = tokio::io::duplex(1 << 16);
                open.send(far).unwrap();
                send(&mut w, &call(10 + round).to_string()).await.unwrap();
                let (wr, mut ww) = tokio::io::split(window);
                let mut wr = BufReader::new(wr).lines();
                let mut got = vec![];
                for _ in 0..3 {
                    got.push(serde_json::from_str::<Value>(&timeout(Duration::from_secs(5), wr.next_line()).await.unwrap().unwrap().unwrap()).unwrap());
                }
                assert!(got[0]["id"] == HELLO && got[1]["method"] == "notifications/initialized" && got[2]["id"] == 10 + round, "{got:?}");
                send(&mut ww, &serde_json::json!({"jsonrpc":"2.0","id":HELLO,"result":{}}).to_string()).await.unwrap();
                send(&mut ww, &serde_json::json!({"jsonrpc":"2.0","id":10 + round,"result":{"ok":round}}).to_string()).await.unwrap();
                assert_eq!(hear!()["result"]["ok"], round);
                // Zurückgezogene Anfragen erfährt auch das Fenster, eine offene endet mit ihm
                send(&mut w, &call(20 + round).to_string()).await.unwrap();
                send(&mut w, &call(90 + round).to_string()).await.unwrap();
                say!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":90 + round}});
                wr.next_line().await.unwrap();
                wr.next_line().await.unwrap();
                assert!(wr.next_line().await.unwrap().unwrap().contains("cancelled"));
                drop((wr, ww));
                let a = hear!();
                assert!(a["id"] == 20 + round && a["error"].is_object(), "{a}");
            }
            // Geht der Assistent, verliert das Fenster sofort die Verbindung und damit jede Rückfrage
            let (window, far) = tokio::io::duplex(1 << 16);
            open.send(far).unwrap();
            send(&mut w, &call(30).to_string()).await.unwrap();
            (window, r, w)
        };
        let (done, wait) = oneshot::channel();
        let after = async move {
            let (window, r, w) = talk.await;
            let mut l = BufReader::new(window).lines();
            for _ in 0..3 {
                l.next_line().await.unwrap();
            }
            drop((r, w));
            let _ = done.send(timeout(Duration::from_secs(5), l.next_line()).await.expect("sofort getrennt").unwrap());
        };
        let (m, ()) = tokio::join!(mediate(r, w, connect), after);
        assert!(m.is_ok() && wait.await.unwrap().is_none());
    }
}
