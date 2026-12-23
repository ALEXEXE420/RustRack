//! Griff auf einen verbundenen Server. Alle Reiter und der MCP-Server arbeiten damit, gleich ob mit oder ohne Agent.

use crate::connect::{Ssh, Target, as_root, exec, install, quote};
use anyhow::{Context, Result, bail};
use russh::ChannelMsg;
use rustrack_shared::protocol::{FileAction, FileReport, encode};
use rustrack_shared::rights::{Rights, Scope, Screen};
use rustrack_shared::services::{self, valid_unit};
use rustrack_shared::{AgentInfo, BRIDGE_COMMAND, Op, PROTOCOL_VERSION, Reply, Request, Response, SignalKind, Snapshot};
use russh_sftp::client::SftpSession;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

pub static RUNTIME: LazyLock<tokio::runtime::Runtime> =
    LazyLock::new(|| tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().build().expect("Tokio startet"));

const GONE: &str = "Die Verbindung zum Server ist beendet.";

type Answer = std::result::Result<Reply, String>;

struct Inner {
    ssh: Ssh,
    target: Target,
    agent: Option<AgentInfo>,
    /// Ohne Agent verbunden, obwohl einer auf dem Server läuft
    unused_agent: AtomicBool,
    rights: Rights,
    tx: mpsc::UnboundedSender<String>,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
    next: AtomicU64,
    last: Mutex<Option<Snapshot>>,
    sftp: tokio::sync::Mutex<Option<Arc<SftpSession>>>,
}

#[derive(Clone)]
pub struct Link(Arc<Inner>);

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Link").field(&self.0.agent).finish()
    }
}

impl Link {
    /// `tx` nimmt die fertigen Zeilen an den Agent entgegen; ohne Agent bleibt es ungenutzt.
    pub fn new(ssh: Ssh, target: Target, agent: Option<AgentInfo>, tx: mpsc::UnboundedSender<String>) -> Link {
        let rights = match &agent {
            Some(a) => a.rights.clone(),
            // Ohne Agent entscheidet allein Linux, was der User darf
            None => Rights { kill: true, services: Scope::All, autostart: true, console: true, files: true, ..Default::default() },
        };
        Link(Arc::new(Inner {
            ssh,
            target,
            agent,
            unused_agent: AtomicBool::new(false),
            rights,
            tx,
            waiting: Mutex::default(),
            next: AtomicU64::new(1),
            last: Mutex::default(),
            sftp: Default::default(),
        }))
    }

    pub fn agent(&self) -> Option<&AgentInfo> {
        self.0.agent.as_ref()
    }
    pub fn unused_agent(&self) -> bool {
        self.0.unused_agent.load(Ordering::Relaxed)
    }
    pub fn set_unused_agent(&self, there: bool) {
        self.0.unused_agent.store(there, Ordering::Relaxed);
    }
    pub fn rights(&self) -> &Rights {
        &self.0.rights
    }
    pub fn target(&self) -> &Target {
        &self.0.target
    }
    pub fn ssh(&self) -> &Ssh {
        &self.0.ssh
    }
    pub fn last(&self) -> Option<Snapshot> {
        self.0.last.lock().unwrap().clone()
    }
    pub fn set_last(&self, s: Snapshot) {
        *self.0.last.lock().unwrap() = Some(s);
    }

    pub fn answered(&self, id: u64, result: Answer) {
        if let Some(tx) = self.0.waiting.lock().unwrap().remove(&id) {
            let _ = tx.send(result);
        }
    }
    /// Niemand wartet mehr vergeblich.
    pub fn ended(&self) {
        self.0.waiting.lock().unwrap().clear();
    }

    /// Startet im Hintergrund; das Ergebnis lässt sich in der Oberfläche abwarten.
    pub fn spawn<T: Send + 'static, F: Future<Output = T> + Send + 'static>(&self, f: impl FnOnce(Link) -> F) -> oneshot::Receiver<T> {
        let (tx, rx) = oneshot::channel();
        let task = f(self.clone());
        RUNTIME.spawn(async move {
            let _ = tx.send(task.await);
        });
        rx
    }

    pub async fn ask(&self, op: Op) -> Answer {
        if self.0.agent.is_none() {
            return self.ask_shell(op).await.map_err(|e| format!("{e:#}"));
        }
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.0.waiting.lock().unwrap().insert(id, tx);
        if self.0.tx.send(encode(&Request { id, op })).is_err() {
            self.0.waiting.lock().unwrap().remove(&id);
        }
        rx.await.unwrap_or_else(|_| Err(GONE.into()))
    }

    /// Führt eine Dateiaktion aus und meldet sie dem Agent fürs Protokoll. Übertragungen meldet er schon am Anfang: Sie können lange
    /// dauern, und wer das Programm mittendrin schließt, soll trotzdem darin stehen.
    pub async fn logged<T>(&self, action: FileAction, paths: &[String], to: Option<&str>, f: impl Future<Output = Result<T>>) -> Result<T> {
        let early = matches!(action, FileAction::Upload | FileAction::Download);
        if early {
            self.report(action, paths, to, None);
        }
        let r = f.await;
        if !early || r.is_err() {
            self.report(action, paths, to, r.as_ref().err().map(|e| format!("{e:#}")).as_deref());
        }
        r
    }

    fn report(&self, action: FileAction, paths: &[String], to: Option<&str>, error: Option<&str>) {
        // Ältere Agents kennen die Meldung nicht
        if self.agent().is_some_and(|a| !crate::update::newer("0.6.0", &a.version)) {
            let id = self.0.next.fetch_add(1, Ordering::Relaxed);
            let _ = self.0.tx.send(encode(&Request { id, op: Op::Report(FileReport::new(action, paths, to, error)) }));
        }
    }

    /// Alternativweg: dieselben Aktionen über SSH-Befehle.
    async fn ask_shell(&self, op: Op) -> Result<Reply> {
        let ssh = self.ssh();
        match op {
            Op::Services => {
                let show = exec(ssh, services::SHOW, b"").await?;
                let files = exec(ssh, services::FILES, b"").await?;
                if show.code != 0 {
                    bail!("systemctl geht auf diesem Server nicht. {}", show.err);
                }
                Ok(Reply::Services(services::parse(&show.out, &files.out)))
            }
            Op::ServiceAction { unit, action } if valid_unit(&unit) => {
                as_root(ssh, self.target(), &format!("systemctl {} -- {}", action.verb(), quote(&unit))).await?.ok()?;
                Ok(Reply::Done)
            }
            Op::Logs { unit } if valid_unit(&unit) => {
                let r = exec(ssh, &format!("journalctl -u {} -n 300 -r --no-pager -o short-iso", quote(&unit)), b"").await?;
                Ok(Reply::Text(if r.out.trim().is_empty() { r.err } else { r.out }))
            }
            Op::Signal { pid, start, signal } => {
                let sig = if signal == SignalKind::Kill { "KILL" } else { "TERM" };
                // Startzeit (Feld 22) vergleichen: Die PID kann inzwischen einem anderen Prozess gehören
                let c = format!(
                    "s=$(sed 's/.*) //' /proc/{pid}/stat 2>/dev/null | cut -d' ' -f20); \
                     [ \"$s\" = {start} ] || {{ echo 'Den Prozess gibt es nicht mehr.' >&2; exit 1; }}; LC_ALL=C kill -{sig} {pid}"
                );
                let r = exec(ssh, &c, b"").await?;
                if r.err.contains("not permitted") {
                    bail!("Keine Berechtigung: Der Prozess gehört einem anderen User.");
                }
                r.ok()?;
                Ok(Reply::Done)
            }
            _ => bail!("Dafür wird der RustRack Agent auf dem Server gebraucht."),
        }
    }

    pub async fn sftp(&self) -> Result<Arc<SftpSession>> {
        if !self.0.rights.files {
            bail!("Dieser Account hat kein Recht auf Dateien.");
        }
        let mut cached = self.0.sftp.lock().await;
        // Eine abgerissene Sitzung fällt hier auf und wird ersetzt
        if let Some(s) = &*cached
            && s.canonicalize(".").await.is_ok()
        {
            return Ok(s.clone());
        }
        let ch = self.ssh().channel_open_session().await?;
        ch.request_subsystem(true, "sftp").await?;
        let s = Arc::new(SftpSession::new(ch.into_stream()).await.context("SFTP öffnen")?);
        *cached = Some(s.clone());
        Ok(s)
    }

    /// Eigene Sitzung für eine Übertragung: Die Dateiliste bleibt daneben bedienbar. Mehr Pakete unterwegs bringen auf langen
    /// Leitungen mehr Tempo, und eine langsame Platte darf sich beim Schreiben Zeit lassen.
    pub async fn transfer(&self) -> Result<SftpSession> {
        if !self.0.rights.files {
            bail!("Dieser Account hat kein Recht auf Dateien.");
        }
        let ch = self.ssh().channel_open_session().await?;
        ch.request_subsystem(true, "sftp").await?;
        let config = russh_sftp::client::Config { max_concurrent_reads: 64, max_concurrent_writes: 64, request_timeout_secs: 300, ..Default::default() };
        SftpSession::new_with_config(ch.into_stream(), config).await.context("SFTP öffnen")
    }

    /// Eigene Verbindung zum Agent, die nach der Antwort allein dieser Anfrage gehört (Bildschirm, Konsole eines Dienstes).
    pub async fn open(&self, op: Op) -> Result<(Reply, impl AsyncBufRead + Send + Unpin + 'static, impl AsyncWrite + Send + Unpin + 'static)> {
        if op == Op::ScreenOpen && self.0.rights.screen == Screen::None {
            bail!("Dieser Account hat kein Recht auf den Bildschirm.");
        }
        let ch = self.ssh().channel_open_session().await?;
        ch.exec(true, BRIDGE_COMMAND).await?;
        let (r, mut w) = tokio::io::split(ch.into_stream());
        let mut r = BufReader::with_capacity(256 * 1024, r);
        let mut reply = Reply::Done;
        for op in [Op::Hello { protocol: PROTOCOL_VERSION }, op] {
            w.write_all(encode(&Request { id: 1, op }).as_bytes()).await?;
            let mut line = String::new();
            r.read_line(&mut line).await?;
            match serde_json::from_str(&line).context("Antwort des Agents nicht lesbar")? {
                Response::Answer { result: Ok(a), .. } => reply = a,
                Response::Answer { result: Err(e), .. } => bail!(e),
                Response::Snapshot(_) => bail!("unerwartete Antwort des Agents"),
            }
        }
        Ok((reply, r, w))
    }

    /// Führt einen Befehl als der angemeldete Linux-User aus; höchstens `max` Bytes Ausgabe.
    pub async fn run(&self, command: &str, max: usize) -> Result<String> {
        if !self.0.rights.console {
            bail!("Dieser Account hat kein Recht auf die Konsole.");
        }
        let mut ch = self.ssh().channel_open_session().await?;
        ch.exec(true, command).await?;
        ch.eof().await?;
        let (mut out, mut code) = (Vec::new(), None);
        while let Some(m) = ch.wait().await {
            match m {
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                    out.extend_from_slice(&data);
                    if out.len() > max {
                        out.truncate(max);
                        let _ = ch.close().await;
                        return Ok(format!("{}\n[Ausgabe gekürzt, Befehl abgebrochen]", String::from_utf8_lossy(&out)));
                    }
                }
                ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                _ => {}
            }
        }
        let code = code.map_or("unbekannt".into(), |c| c.to_string());
        Ok(format!("{}\n[Rückgabewert: {code}]", String::from_utf8_lossy(&out)))
    }

    /// Spielt die Agent-Version ein, die dieser Client mitbringt. Danach muss neu verbunden werden.
    pub async fn update_agent(&self) -> Result<()> {
        install(self.ssh(), self.target()).await
    }
}
