//! Verbindung zu einem Server: SSH-Login, Prüfung des Agents, Installation und der laufende Datenstrom.
//!
//! Alles läuft auf einem eigenen Tokio-Thread. Die Oberfläche schickt [`Cmd`] und bekommt [`Update`]; sie wartet nie auf das Netz.

use crate::link::{Link, RUNTIME};
use crate::store::Mode;
use anyhow::{Context, Result, anyhow, bail};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use russh::client::{self, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh::{ChannelMsg, Disconnect};
use rustrack_shared::protocol::encode;
use rustrack_shared::{
    AGENT_PATH, AgentInfo, BRIDGE_COMMAND, CHECK_COMMAND, Op, PROTOCOL_VERSION, Raw, Reply, Request, Response, SERVICE_NAME, Sampler, Snapshot,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

const INTERVAL: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UNIT: &str = include_str!("../../server/rustrack-agent.service");

#[derive(Clone)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub key_path: Option<PathBuf>,
    /// Passwort, bei Anmeldung mit Schlüssel dessen Passphrase
    pub secret: String,
    pub mode: Mode,
    /// Fingerabdruck, dem der Nutzer früher zugestimmt hat
    pub known_host: Option<String>,
}

/// Antwort auf die Nachfrage, wenn der Agent fehlt oder nicht passt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Install,
    Agentless,
}

#[derive(Debug)]
pub enum Cmd {
    TrustHost(bool),
    Choose(Choice),
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentState {
    Missing,
    Stopped,
    /// Version und Protokoll passen nicht zu diesem Client
    Other(String),
}

#[derive(Debug)]
pub enum Update {
    Step(&'static str),
    /// Der Server ist noch unbekannt: Der Nutzer muss den Fingerabdruck bestätigen.
    UnknownHost { fingerprint: String },
    AgentNeeded(AgentState),
    Ready(Link),
    Snapshot(Box<Snapshot>),
    /// Ende der Verbindung mit Grund
    Closed(String),
}

/// Solange dieser Griff lebt, besteht die Verbindung.
pub struct Connection {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl Connection {
    pub fn open(target: Target) -> (Connection, UnboundedReceiver<Update>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (up, updates) = unbounded();
        RUNTIME.spawn(async move {
            let why = match run(target, rx, up.clone()).await {
                Ok(()) => return,
                Err(e) => format!("{e:#}"),
            };
            let _ = up.unbounded_send(Update::Closed(why));
        });
        (Connection { tx }, updates)
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

pub struct HostCheck {
    known: Option<String>,
    up: UnboundedSender<Update>,
    answer: Option<oneshot::Receiver<bool>>,
    refused: Arc<std::sync::Mutex<Option<String>>>,
}

impl client::Handler for HostCheck {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        let fp = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        let refuse = |why: String| *self.refused.lock().unwrap() = Some(why);
        match &self.known {
            Some(k) if *k == fp => Ok(true),
            Some(k) => {
                refuse(format!(
                    "Der Schlüssel des Servers hat sich geändert. Entweder wurde der Server neu aufgesetzt, oder jemand gibt sich \
                     für ihn aus. Es wurde nichts übertragen. Bekannt: {k}, jetzt: {fp}"
                ));
                Ok(false)
            }
            None => {
                let _ = self.up.unbounded_send(Update::UnknownHost { fingerprint: fp.clone() });
                let ok = match self.answer.take() {
                    Some(a) => a.await.unwrap_or(false),
                    None => false,
                };
                if ok {
                    self.known = Some(fp);
                } else {
                    refuse("Abgebrochen: Der Server wurde nicht bestätigt.".into());
                }
                Ok(ok)
            }
        }
    }
}

pub type Ssh = Arc<Handle<HostCheck>>;

/// Ein Wort für die Shell, egal welche Zeichen darin stehen
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

async fn run(t: Target, mut rx: mpsc::UnboundedReceiver<Cmd>, up: UnboundedSender<Update>) -> Result<()> {
    let step = |s| drop(up.unbounded_send(Update::Step(s)));
    step("Verbindung wird aufgebaut …");
    let ssh = Arc::new(login(&t, &mut rx, &up).await?);

    let agentless = t.mode == Mode::Agentless;
    if !agentless {
        step("Agent wird geprüft …");
        let mut state = agent_state(&ssh).await?;
        while let Some(s) = state {
            let _ = up.unbounded_send(Update::AgentNeeded(s));
            match next_choice(&mut rx).await {
                None => return bye(&ssh).await,
                Some(Choice::Agentless) => return without_agent(&ssh, &t, rx, &up).await,
                Some(Choice::Install) => {
                    step("Agent wird installiert …");
                    install(&ssh, &t).await.context("Installation fehlgeschlagen")?;
                    state = agent_state(&ssh).await?;
                    if let Some(s) = &state {
                        bail!("Der Agent wurde installiert, antwortet aber nicht ({s:?}). Details auf dem Server: journalctl -u {SERVICE_NAME}");
                    }
                }
            }
        }
        return with_agent(&ssh, &t, rx, &up).await;
    }
    without_agent(&ssh, &t, rx, &up).await
}

async fn bye(ssh: &Ssh) -> Result<()> {
    let _ = ssh.disconnect(Disconnect::ByApplication, "", "").await;
    Ok(())
}

async fn next_choice(rx: &mut mpsc::UnboundedReceiver<Cmd>) -> Option<Choice> {
    loop {
        if let Cmd::Choose(c) = rx.recv().await? {
            return Some(c);
        }
    }
}

async fn login(t: &Target, rx: &mut mpsc::UnboundedReceiver<Cmd>, up: &UnboundedSender<Update>) -> Result<Handle<HostCheck>> {
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(10)),
        keepalive_max: 3,
        nodelay: true,
        ..Default::default()
    });
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect((t.host.as_str(), t.port)))
        .await
        .map_err(|_| anyhow!("Der Server {}:{} antwortet nicht.", t.host, t.port))?
        .with_context(|| format!("{}:{} ist nicht erreichbar", t.host, t.port))?;
    let (trust, answer) = oneshot::channel();
    let refused = Arc::new(std::sync::Mutex::new(None));
    let check = HostCheck { known: t.known_host.clone(), up: up.clone(), answer: Some(answer), refused: refused.clone() };
    let connecting = client::connect_stream(config, stream, check);
    tokio::pin!(connecting);
    let mut trust = Some(trust);
    let connected = loop {
        tokio::select! {
            r = &mut connecting => break r,
            cmd = rx.recv() => match cmd {
                Some(Cmd::TrustHost(ok)) => if let Some(tx) = trust.take() { let _ = tx.send(ok); },
                Some(_) => {}
                None => bail!("abgebrochen"),
            }
        }
    };
    let mut ssh = match connected {
        Ok(s) => s,
        Err(e) => bail!(refused.lock().unwrap().take().unwrap_or_else(|| format!("SSH-Verbindung fehlgeschlagen: {e:#}"))),
    };

    let _ = up.unbounded_send(Update::Step("Anmeldung läuft …"));
    let ok = match &t.key_path {
        Some(path) => {
            let pass = (!t.secret.is_empty()).then_some(t.secret.as_str());
            let key = load_secret_key(path, pass).with_context(|| format!("SSH-Schlüssel {} lesen", path.display()))?;
            let hash = ssh.best_supported_rsa_hash().await?.flatten();
            ssh.authenticate_publickey(&t.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await?.success()
        }
        None => ssh.authenticate_password(&t.user, &t.secret).await?.success() || keyboard_login(&mut ssh, t).await?,
    };
    if !ok {
        bail!("Anmeldung abgelehnt. Bitte Benutzername und {} prüfen.", if t.key_path.is_some() { "SSH-Schlüssel" } else { "Passwort" });
    }
    Ok(ssh)
}

/// Manche Server nehmen das Passwort nur auf dem Weg „keyboard-interactive“. Beantwortet wird nur eine einzelne verdeckte Frage;
/// alles andere (z. B. ein zweiter Faktor) soll nicht blind das Passwort bekommen.
async fn keyboard_login(ssh: &mut Handle<HostCheck>, t: &Target) -> Result<bool> {
    let mut r = ssh.authenticate_keyboard_interactive_start(&t.user, None).await?;
    let mut sent = false;
    loop {
        r = match r {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = match prompts.as_slice() {
                    [] => vec![],
                    [p] if !p.echo && !sent => {
                        sent = true;
                        vec![t.secret.clone()]
                    }
                    _ => bail!("Der Server verlangt eine zusätzliche Bestätigung, die RustRack noch nicht unterstützt."),
                };
                ssh.authenticate_keyboard_interactive_respond(answers).await?
            }
        };
    }
}

pub struct Output {
    pub code: u32,
    pub out: String,
    pub err: String,
}

impl Output {
    pub fn ok(self) -> Result<String> {
        match self.code {
            0 => Ok(self.out),
            c if self.err.is_empty() => bail!("Der Server meldet Fehler {c}."),
            _ => bail!("{}", self.err),
        }
    }
}

/// Führt den Befehl als root aus: direkt, mit sudo ohne Passwort oder mit dem Passwort der Anmeldung.
pub async fn as_root(ssh: &Ssh, t: &Target, command: &str) -> Result<Output> {
    if exec(ssh, "id -u", b"").await?.out.trim() == "0" {
        return exec(ssh, command, b"").await;
    }
    let inner = quote(command);
    if exec(ssh, "sudo -n true", b"").await?.code == 0 {
        return exec(ssh, &format!("sudo -n sh -c {inner}"), b"").await;
    }
    if t.key_path.is_some() {
        bail!("Bei Anmeldung mit SSH-Schlüssel braucht der User sudo ohne Passwort (oder man meldet sich als root an).");
    }
    // Das Passwort geht über die Eingabe, nie in die Befehlszeile: Die könnte jeder auf dem Server mitlesen.
    exec(ssh, &format!("sudo -S -p '' sh -c {inner}"), format!("{}\n", t.secret).as_bytes()).await
}

pub async fn exec(ssh: &Ssh, command: &str, stdin: &[u8]) -> Result<Output> {
    let mut ch = ssh.channel_open_session().await?;
    ch.exec(true, command).await?;
    if !stdin.is_empty() {
        ch.data(stdin).await?;
    }
    ch.eof().await?;
    let (mut out, mut err, mut code) = (Vec::new(), Vec::new(), None);
    while let Some(m) = ch.wait().await {
        match m {
            ChannelMsg::Data { data } => out.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, .. } => err.extend_from_slice(&data),
            ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
            _ => {}
        }
    }
    Ok(Output {
        code: code.unwrap_or(255),
        out: String::from_utf8_lossy(&out).into_owned(),
        err: String::from_utf8_lossy(&err).trim().to_string(),
    })
}

/// `None` = installiert, passend und läuft.
async fn agent_state(ssh: &Ssh) -> Result<Option<AgentState>> {
    let r = exec(ssh, CHECK_COMMAND, b"").await?;
    if r.code == 44 {
        return Ok(Some(AgentState::Missing));
    }
    let words: Vec<&str> = r.out.split_whitespace().collect();
    let protocol = words.iter().position(|w| *w == "protocol").and_then(|i| words.get(i + 1)?.parse::<u32>().ok());
    if protocol != Some(PROTOCOL_VERSION) {
        return Ok(Some(AgentState::Other(words.get(1).unwrap_or(&"unbekannt").to_string())));
    }
    Ok((r.code != 0).then_some(AgentState::Stopped))
}

include!(concat!(env!("OUT_DIR"), "/agents.rs"));

/// Im fertigen Programm steckt der Agent schon drin. Beim Entwickeln liegt er daneben im Ordner „agent“
/// (`RUSTRACK_AGENT_DIR`: anderer Ordner).
fn agent_binary(arch: &str) -> Result<Vec<u8>> {
    let name = match arch {
        "x86_64" | "amd64" => "rustrack-agent-x86_64",
        "aarch64" | "arm64" => "rustrack-agent-aarch64",
        a => bail!("Für die Architektur „{a}“ gibt es keinen Agent."),
    };
    if let Some((_, data)) = AGENTS.iter().find(|(n, _)| *n == name) {
        return Ok(data.to_vec());
    }
    let dir = match std::env::var_os("RUSTRACK_AGENT_DIR") {
        Some(d) => PathBuf::from(d),
        None => std::env::current_exe()?.with_file_name("agent"),
    };
    let path = dir.join(name);
    std::fs::read(&path).with_context(|| format!("Agent-Datei fehlt: {}", path.display()))
}

/// Lädt den Agent per SFTP hoch und richtet ihn als systemd-Dienst ein.
pub async fn install(ssh: &Ssh, t: &Target) -> Result<()> {
    let probe = exec(ssh, "uname -m; test -d /run/systemd/system && echo systemd", b"").await?;
    let mut lines = probe.out.lines();
    let bin = agent_binary(lines.next().unwrap_or_default().trim())?;
    if lines.next() != Some("systemd") {
        bail!("Auf dem Server läuft kein systemd.");
    }
    // Eigener, nur für diesen User lesbarer Ordner: In /tmp kann so niemand die Datei vor dem Einrichten austauschen
    let dir = exec(ssh, "umask 077; mktemp -d /tmp/rustrack.XXXXXXXXXX", b"").await?.out.trim().to_string();
    if !dir.starts_with("/tmp/rustrack.") || !dir.bytes().all(|b| b.is_ascii_alphanumeric() || b"/.".contains(&b)) {
        bail!("Kein Platz für die Übertragung in /tmp.");
    }
    let result = upload_and_setup(ssh, t, &dir, &bin).await;
    let _ = exec(ssh, &format!("rm -rf {dir}"), b"").await;
    result
}

async fn upload_and_setup(ssh: &Ssh, t: &Target, dir: &str, bin: &[u8]) -> Result<()> {
    let ch = ssh.channel_open_session().await?;
    ch.request_subsystem(true, "sftp").await?;
    let sftp = russh_sftp::client::SftpSession::new(ch.into_stream()).await.context("SFTP öffnen")?;
    for (name, data) in [("agent", bin), ("unit", UNIT.as_bytes())] {
        let mut f = sftp.create(format!("{dir}/{name}")).await?;
        f.write_all(data).await?;
        f.shutdown().await?;
    }
    let _ = sftp.close().await;

    let user = quote(&t.user);
    let setup = format!(
        "set -e; install -o root -g root -m 755 {dir}/agent {AGENT_PATH}.neu; mv -f {AGENT_PATH}.neu {AGENT_PATH}; \
         install -o root -g root -m 644 {dir}/unit /etc/systemd/system/{SERVICE_NAME}; \
         {AGENT_PATH} init-admin {user}; \
         systemctl daemon-reload; systemctl enable --quiet {SERVICE_NAME}; systemctl restart {SERVICE_NAME}; \
         for i in 1 2 3 4 5 6 7 8 9 10; do test -S /run/rustrack/agent.sock && exit 0; sleep 0.3; done; exit 45"
    );
    let r = as_root(ssh, t, &setup).await?;
    if r.code == 45 {
        bail!("Der Dienst startet nicht. Details auf dem Server: journalctl -u {SERVICE_NAME}");
    }
    r.ok().map(drop)
}

async fn with_agent(ssh: &Ssh, t: &Target, mut rx: mpsc::UnboundedReceiver<Cmd>, up: &UnboundedSender<Update>) -> Result<()> {
    let mut ch = ssh.channel_open_session().await?;
    ch.exec(true, BRIDGE_COMMAND).await?;
    ch.data(encode(&Request { id: 0, op: Op::Hello { protocol: PROTOCOL_VERSION } }).as_bytes()).await?;
    let (tx, mut lines) = mpsc::unbounded_channel::<String>();
    let mut link: Option<Link> = None;
    let mut buf = Vec::<u8>::new();
    let mut err = String::new();
    let result = loop {
        tokio::select! {
            cmd = rx.recv() => if cmd.is_none() {
                break bye(ssh).await;
            },
            line = lines.recv() => if let Some(l) = line {
                ch.data(l.as_bytes()).await?;
            },
            msg = ch.wait() => match msg {
                Some(ChannelMsg::Data { data }) => {
                    buf.extend_from_slice(&data);
                    while let Some(n) = buf.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = buf.drain(..=n).collect();
                        match (serde_json::from_slice::<Response>(&line).context("Antwort des Agents nicht lesbar")?, &link) {
                            (Response::Snapshot(s), Some(link)) => {
                                link.set_last((*s).clone());
                                let _ = up.unbounded_send(Update::Snapshot(s));
                            }
                            (Response::Answer { result: Ok(Reply::Hello(info)), .. }, None) => {
                                let l = Link::new(ssh.clone(), t.clone(), Some(AgentInfo { ..*info }), tx.clone());
                                let _ = up.unbounded_send(Update::Ready(l.clone()));
                                link = Some(l);
                                ch.data(encode(&Request { id: 0, op: Op::Watch { interval_ms: INTERVAL.as_millis() as u64 } }).as_bytes()).await?;
                            }
                            (Response::Answer { id, result }, Some(link)) => link.answered(id, result),
                            (Response::Answer { result: Err(e), .. }, None) => bail!(e),
                            _ => {}
                        }
                    }
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => err.push_str(&String::from_utf8_lossy(&data)),
                Some(_) => {}
                None if err.trim().is_empty() => break Err(anyhow!("Die Verbindung zum Server wurde beendet.")),
                None => break Err(anyhow!("{}", err.trim())),
            }
        }
    };
    drop(lines);
    if let Some(l) = link {
        l.ended();
    }
    result
}

/// Alternativweg: dieselben Daten über normale SSH-Befehle, mit den Rechten des angemeldeten Users.
async fn without_agent(ssh: &Ssh, t: &Target, mut rx: mpsc::UnboundedReceiver<Cmd>, up: &UnboundedSender<Update>) -> Result<()> {
    let mut sampler = Sampler::default();
    let dump = format!("sh -c '{}'", rustrack_shared::proc::SHELL_DUMP);
    let first = exec(ssh, &dump, b"").await?;
    let raw = Raw::from_dump(&first.out)
        .with_context(|| format!("Die Werte von {} sind nicht lesbar (ps und cat werden gebraucht). {}", t.host, first.err))?;
    let link = Link::new(ssh.clone(), t.clone(), None, mpsc::unbounded_channel().0);
    link.set_unused_agent(matches!(agent_state(ssh).await, Ok(None)));
    let _ = up.unbounded_send(Update::Ready(link.clone()));
    let show = |s: Snapshot| {
        link.set_last(s.clone());
        let _ = up.unbounded_send(Update::Snapshot(Box::new(s)));
    };
    show(sampler.sample(&raw));
    // Ohne Agent kostet jeder Stand mehrere Prozesse auf dem Server, deshalb seltener. Nur der zweite kommt schnell: Erst aus
    // zwei Ständen entstehen Prozentwerte.
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_millis(300), INTERVAL * 2);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            cmd = rx.recv() => if cmd.is_none() {
                return bye(ssh).await;
            },
            _ = tick.tick() => {
                // Ein einzelner unvollständiger Stand wird übergangen
                if let Some(raw) = Raw::from_dump(&exec(ssh, &dump, b"").await?.out) {
                    show(sampler.sample(&raw));
                }
            }
        }
    }
}
