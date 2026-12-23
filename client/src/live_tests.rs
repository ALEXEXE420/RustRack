//! Der ganze Weg gegen den Testcontainer (tools/testserver), vom unbekannten Server bis zum laufenden Agent.
//! Aufruf: tools/test.ps1

use crate::connect::*;
use crate::link::Link;
use crate::store::Mode;
use crate::{rfb, sftp};
use russh_sftp::client::SftpSession;
use russh_sftp::client::fs::Metadata;
use russh_sftp::protocol::OpenFlags;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use rustrack_shared::protocol::FileAction;
use rustrack_shared::rights::{Account, Rights, Role, Scope, Screen};
use rustrack_shared::services::Action;
use rustrack_shared::{Op, Reply, SignalKind};
use std::sync::atomic::Ordering;
use std::time::Duration;

type Updates = UnboundedReceiver<Update>;

fn open(user: &str, secret: &str, mode: Mode, known: Option<&str>) -> (Connection, Updates) {
    Connection::open(Target {
        host: "127.0.0.1".into(),
        port: std::env::var("RUSTRACK_TEST_PORT").map_or(2223, |p| p.parse().unwrap()),
        user: user.into(),
        key_path: None,
        secret: secret.into(),
        mode,
        known_host: known.map(Into::into),
    })
}

async fn next(rx: &mut Updates) -> Update {
    loop {
        match tokio::time::timeout(Duration::from_secs(40), rx.next()).await.expect("Antwort bleibt aus").expect("Kanal zu") {
            Update::Step(_) => {}
            u => return u,
        }
    }
}

async fn closed(rx: &mut Updates, text: &str) {
    match next(rx).await {
        Update::Closed(why) => assert!(why.contains(text), "{why}"),
        other => panic!("sollte enden ({text}), kam aber: {other:?}"),
    }
}

async fn find(rx: &mut Updates, name: &str, user: &str) -> (u32, u64) {
    for _ in 0..5 {
        if let Update::Snapshot(s) = next(rx).await
            && let Some(p) = s.procs.iter().find(|p| p.name.starts_with(name) && p.user == user)
        {
            return (p.pid, p.start);
        }
    }
    panic!("Prozess {name} von {user} fehlt");
}

async fn signal(l: &Link, (pid, start): (u32, u64)) -> Option<String> {
    l.ask(Op::Signal { pid, start, signal: SignalKind::Terminate }).await.err()
}

async fn ready(rx: &mut Updates) -> Link {
    match next(rx).await {
        Update::Ready(l) => l,
        other => panic!("nicht verbunden: {other:?}"),
    }
}

#[tokio::test]
#[ignore = "braucht den Testcontainer ohne installierten Agent"]
async fn from_unknown_host_to_agent() {
    // Unbekannter Server: erst fragen, bei Nein nichts übertragen
    let (c, mut rx) = open("alex", "test1234", Mode::Agentless, None);
    let Update::UnknownHost { fingerprint: fp } = next(&mut rx).await else { panic!("muss nachfragen") };
    c.send(Cmd::TrustHost(false));
    closed(&mut rx, "nicht bestätigt").await;

    let (_c, mut rx) = open("alex", "test1234", Mode::Ask, Some("SHA256:falsch"));
    closed(&mut rx, "geändert").await;
    let (_c, mut rx) = open("alex", "falsch", Mode::Ask, Some(&fp));
    closed(&mut rx, "Anmeldung abgelehnt").await;

    // Ohne Agent: Werte kommen, eigene Prozesse lassen sich beenden, fremde nicht
    let (c, mut rx) = open("alex", "test1234", Mode::Agentless, Some(&fp));
    let l = ready(&mut rx).await;
    assert!(l.agent().is_none() && !l.rights().accounts);
    let foreign = find(&mut rx, "systemd", "root").await;
    let error = signal(&l, foreign).await.expect("fremder Prozess");
    assert!(error.contains("Keine Berechtigung"), "{error}");
    let own = find(&mut rx, "sleep", "alex").await;
    assert_eq!(signal(&l, (own.0, own.1 + 1)).await.as_deref(), Some("Den Prozess gibt es nicht mehr."));
    assert_eq!(signal(&l, own).await, None);
    // Dienste gehen auch so, mit dem sudo-Passwort der Anmeldung
    let Ok(Reply::Services(all)) = l.ask(Op::Services).await else { panic!("Dienste") };
    assert!(all.iter().any(|s| s.unit == "ssh.service" && s.running()));
    l.ask(Op::ServiceAction { unit: "ssh.service".into(), action: Action::Restart }).await.unwrap();
    assert!(l.ask(Op::Accounts).await.unwrap_err().contains("Agent"));
    let out = l.run("id -un; exit 7", 1000).await.unwrap();
    assert!(out.starts_with("alex\n") && out.contains("[Rückgabewert: 7]"), "{out}");
    files(&l).await;
    drop((c, l));

    // Agent fehlt: ohne sudo-Rechte scheitert die Installation, mit ihnen klappt sie
    let (c, mut rx) = open("gast", "gast1234", Mode::Ask, Some(&fp));
    assert!(matches!(next(&mut rx).await, Update::AgentNeeded(AgentState::Missing)));
    c.send(Cmd::Choose(Choice::Install));
    closed(&mut rx, "Installation fehlgeschlagen").await;
    let (_admin, mut rx) = open("alex", "test1234", Mode::Ask, Some(&fp));
    assert!(matches!(next(&mut rx).await, Update::AgentNeeded(AgentState::Missing)));
    _admin.send(Cmd::Choose(Choice::Install));
    let admin = ready(&mut rx).await;
    let info = admin.agent().expect("mit Agent");
    assert_eq!((info.user.as_str(), info.uid, info.hostname.as_str(), info.role), ("alex", 1000, "testserver", Role::Admin));
    find(&mut rx, "sshd", "root").await;
    files(&admin).await;
    let gone = ["/tmp/gibt-es-nicht".to_string()];
    assert!(admin.logged(FileAction::Delete, &gone, None, async { sftp::delete(&*admin.sftp().await?, &gone[0]).await }).await.is_err());

    // Im Protokoll steht beides, sehen darf es aber nur root, nicht einmal der Admin
    assert!(admin.ask(Op::Audit).await.unwrap_err().contains("nur root"));
    let log = admin.run("echo test1234 | sudo -S -p '' cat /var/lib/rustrack/audit.log", 100_000).await.unwrap();
    let has = |action: &str, ok: bool| log.lines().any(|l| l.contains(r#""user":"alex""#) && l.contains(action) && l.contains(r#""error":null"#) == ok);
    assert!(has("Herunterladen: /home/alex/hin", true) && has("Löschen: /tmp/gibt-es-nicht", false), "{log}");

    // Ohne Account kommt niemand hinein
    let (_c, mut rx) = open("gast", "gast1234", Mode::Ask, Some(&fp));
    closed(&mut rx, "keinen RustRack-Account").await;

    // Neuer Account, der nur zusieht und Dateien darf: Die eingeschränkte Shell lässt Agent und SFTP durch, sonst nichts
    let rights = Rights { files: true, screen: Screen::View, services: Scope::None, ..Default::default() };
    let mut account = Account { name: "mira".into(), role: Role::Custom, rights, locked: false };
    admin.ask(Op::SaveAccount { account: account.clone(), password: Some("geheim-123".into()) }).await.unwrap();
    let (_c, mut rx) = open("mira", "geheim-123", Mode::Ask, Some(&fp));
    let mira = ready(&mut rx).await;
    files(&mira).await;
    assert!(mira.run("id", 1000).await.unwrap_err().to_string().contains("kein Recht"));
    let raw = exec(mira.ssh(), "id; cat /etc/passwd", b"").await.unwrap();
    assert!(raw.code != 0 && raw.out.is_empty(), "die Shell führt Befehle aus: {}", raw.out);
    assert!(mira.ssh().channel_open_session().await.is_ok());

    // Bildschirm: Der Admin richtet ein und tippt, Mira sieht es, kann selbst aber nichts eingeben
    admin.ask(Op::ScreenSetup).await.unwrap();
    admin.ask(Op::ScreenPower { on: true }).await.unwrap();
    // Erst tippen, wenn im Terminal auf dem Bildschirm eine Shell wartet
    let shell = admin.run("timeout 20 sh -c 'until pgrep -u rustrack-desktop -x bash; do sleep 0.1; done'", 1000).await.unwrap();
    assert!(shell.contains("[Rückgabewert: 0]"), "{shell}");
    let (keys, mut mine) = watch(&admin);
    let (blocked, mut theirs) = watch(&mira);
    let quiet = settle(&mut mine).await;
    assert_eq!((quiet.w, quiet.h), (1280, 800));
    assert!(quiet.data == settle(&mut theirs).await.data, "beide sehen dasselbe Bild");
    let press = |to: &tokio::sync::mpsc::UnboundedSender<rfb::Input>, text: &str| {
        for c in text.chars() {
            for down in [true, false] {
                to.send(rfb::Input::Key { down, sym: crate::keys::char_keysym(c) }).unwrap();
            }
        }
    };
    press(&blocked, "touch /tmp/mira\n");
    press(&keys, "touch /tmp/admin\n");
    let typed = settle(&mut theirs).await;
    assert!(typed.data != quiet.data, "Mira sieht, was der Admin tippt");
    let made = admin.run("sleep 0.3; ls /tmp/admin /tmp/mira 2>&1", 1000).await.unwrap();
    assert!(made.contains("/tmp/admin\n") && made.contains("No such file"), "{made}");

    // Sperren trennt sofort und verhindert die nächste Anmeldung
    account.locked = true;
    admin.ask(Op::SaveAccount { account, password: None }).await.unwrap();
    loop {
        if let Update::Closed(_) = next(&mut rx).await {
            break;
        }
    }
    let (_c, mut rx) = open("mira", "geheim-123", Mode::Ask, Some(&fp));
    assert!(matches!(next(&mut rx).await, Update::Closed(_)));
}

/// Was RustRack selbst mit Dateien macht, steht bei laufender Aufzeichnung genau einmal da, unter dem richtigen Namen.
#[tokio::test]
#[ignore = "braucht einen echten Server (keinen Container) mit Agent und eingeschalteter Aufzeichnung"]
async fn recorded_once() {
    use crate::remote;
    let (c, mut rx) = open("root", "test1234", Mode::Agentless, None);
    let Update::UnknownHost { fingerprint: fp } = next(&mut rx).await else { panic!("muss nachfragen") };
    drop(c);
    let (_c, mut rx) = open("root", "test1234", Mode::Ask, Some(&fp));
    let l = ready(&mut rx).await;
    let s = l.sftp().await.unwrap();
    let base = format!("/root/probe-{}", std::process::id());
    let j = |p: &str| sftp::join(&base, p);
    let one = |p: &str| [j(p)];
    let local = std::env::temp_dir().join(format!("rustrack-probe-{}", std::process::id()));
    std::fs::create_dir_all(local.join("neu")).unwrap();
    std::fs::write(local.join("hoch.txt"), b"hallo\n").unwrap();
    let p = sftp::Progress::default();
    l.logged(FileAction::NewFolder, &[base.clone()], None, async { Ok(s.create_dir(base.as_str()).await?) }).await.unwrap();
    s.create_dir(j("ziel")).await.unwrap();
    let up = [local.join("hoch.txt")];
    l.logged(FileAction::Upload, &one("hoch.txt"), None, sftp::upload(&s, &up, &base, &p)).await.unwrap();
    let e = sftp::list(&s, &base).await.unwrap().1.into_iter().find(|e| e.name == "hoch.txt").unwrap();
    let down = [(j("hoch.txt"), e)];
    l.logged(FileAction::Download, &one("hoch.txt"), None, sftp::download(&s, &down, &local.join("neu"), &p)).await.unwrap();
    l.logged(FileAction::Rename, &one("hoch.txt"), Some(&j("um.txt")), async { Ok(s.rename(j("hoch.txt"), j("um.txt")).await?) }).await.unwrap();
    l.logged(FileAction::Edit, &one("um.txt"), None, remote::save_text(&l, &j("um.txt"), "neu\n", false)).await.unwrap();
    l.logged(FileAction::Copy, &one("um.txt"), Some(&j("ziel")), remote::copy(&l, &one("um.txt"), &j("ziel"))).await.unwrap();
    l.logged(FileAction::Delete, &one("ziel/um.txt"), None, sftp::delete(&s, &j("ziel/um.txt"))).await.unwrap();
    l.logged(FileAction::Move, &one("um.txt"), Some(&j("ziel")), remote::move_to(&l, &one("um.txt"), &j("ziel"))).await.unwrap();
    tokio::time::sleep(Duration::from_secs(12)).await;
    let Ok(Reply::Audit(mut all)) = l.ask(Op::AuditSearch { kind: Some(rustrack_shared::protocol::AuditKind::File), search: base.clone() }).await else { panic!("Protokoll") };
    all.reverse();
    let text: Vec<String> = all.iter().map(|e| format!("{} | {} | {}", e.user, e.via, e.action.replace(&base, "~"))).collect();
    println!("{}", text.join("\n"));
    for want in ["Neuer Ordner: ~", "Neuer Ordner: ~/ziel", "Hochladen: ~/hoch.txt", "Herunterladen: ~/hoch.txt", "Umbenennen: ~/hoch.txt → ~/um.txt", "Bearbeiten: ~/um.txt", "Kopieren: ~/um.txt → ~/ziel", "Löschen: ~/ziel/um.txt", "Verschieben: ~/um.txt → ~/ziel"] {
        let n = text.iter().filter(|l| l.split(" | ").nth(2).is_some_and(|a| a == want || a.starts_with(&format!("{want} (")))).count();
        assert_eq!(n, 1, "{want}");
    }
    assert!(text.iter().all(|l| l.starts_with("root | RustRack")));
    sftp::delete(&s, &base).await.unwrap();
    std::fs::remove_dir_all(local).unwrap();
}

fn watch(l: &Link) -> (tokio::sync::mpsc::UnboundedSender<rfb::Input>, UnboundedReceiver<rfb::Frame>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (out, frames) = futures::channel::mpsc::unbounded();
    let run = rfb::run(l.clone(), rx, out);
    tokio::spawn(async move {
        if let Err(e) = run.await {
            println!("Bildschirm beendet: {e:#}");
        }
    });
    (tx, frames)
}

/// Das Bild, sobald sich eine Weile nichts mehr ändert
async fn settle(rx: &mut UnboundedReceiver<rfb::Frame>) -> rfb::Frame {
    let mut last = tokio::time::timeout(Duration::from_secs(20), rx.next()).await.expect("kein Bild").expect("Bildschirm beendet");
    while let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(1200), rx.next()).await {
        last = f;
    }
    last
}

/// Hin und zurück: Ordner mit Unterordner, Umlauten und einer größeren Datei
async fn files(l: &Link) {
    let s = l.transfer().await.unwrap();
    let dir = std::env::temp_dir().join(format!("rustrack-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("hin/unter")).unwrap();
    let big: Vec<u8> = (0..20_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    std::fs::write(dir.join("hin/groß.bin"), &big).unwrap();
    std::fs::write(dir.join("hin/unter/leer"), b"").unwrap();
    let (home, _) = sftp::list(&s, ".").await.unwrap();
    let p = sftp::Progress::default();
    let start = std::time::Instant::now();
    sftp::upload(&s, &[dir.join("hin")], &home, &p).await.unwrap();
    println!("hochgeladen mit {:.0} MB/s", 20. / start.elapsed().as_secs_f64());
    assert_eq!((p.done.load(Ordering::Relaxed), p.total.load(Ordering::Relaxed)), (20_000_000, 20_000_000));
    let (_, all) = sftp::list(&s, &home).await.unwrap();
    let e = all.into_iter().find(|e| e.name == "hin" && e.dir).unwrap();
    let remote = sftp::join(&home, "hin");
    std::fs::create_dir(dir.join("her")).unwrap();
    let start = std::time::Instant::now();
    let paths = [remote.clone()];
    l.logged(FileAction::Download, &paths, None, sftp::download(&s, &[(remote.clone(), e)], &dir.join("her"), &Default::default())).await.unwrap();
    println!("heruntergeladen mit {:.0} MB/s", 20. / start.elapsed().as_secs_f64());
    assert!(std::fs::read(dir.join("her/hin/groß.bin")).unwrap() == big);
    assert!(dir.join("her/hin/unter/leer").is_file());
    let stop = sftp::Progress::default();
    stop.cancel.store(true, Ordering::Relaxed);
    assert!(sftp::upload(&s, &[dir.join("hin")], &home, &stop).await.unwrap_err().to_string().contains("abgebrochen"));
    resume(l, &s, &dir, &home, &big).await;
    sftp::delete(&s, &remote).await.unwrap();
    assert!(!s.try_exists(remote.as_str()).await.unwrap());
    assert!(sftp::list(&s, "/root").await.is_err());
    std::fs::remove_dir_all(&dir).unwrap();
    remote_ops(l).await;
}

async fn write(s: &SftpSession, path: &str, data: &[u8], mode: u32) {
    let mut f = s.create(path).await.unwrap();
    f.write_all(data).await.unwrap();
    f.shutdown().await.unwrap();
    s.set_metadata(path, Metadata { permissions: Some(mode), ..Metadata::empty() }).await.unwrap();
}

async fn read(s: &SftpSession, path: &str) -> Vec<u8> {
    let mut v = vec![];
    tokio::io::AsyncReadExt::read_to_end(&mut s.open(path).await.unwrap(), &mut v).await.unwrap();
    v
}

/// Kopieren, Verschieben, Entpacken, Festplatten und der Texteditor; mit und ohne Recht auf Befehle
async fn remote_ops(l: &Link) {
    use crate::remote;
    let s = l.sftp().await.unwrap();
    let home = s.canonicalize(".").await.unwrap();
    let base = sftp::join(&home, "ops");
    let j = |p: &str| sftp::join(&base, p);
    let _ = sftp::delete(&s, &base).await;
    for d in ["", "a", "b", "a/tief"] {
        s.create_dir(if d.is_empty() { base.clone() } else { j(d) }).await.unwrap();
    }
    write(&s, &j("a/x.txt"), b"hallo\n", 0o640).await;
    write(&s, &j("a/tief/y.sh"), b"#!/bin/sh\n", 0o750).await;
    remote::make_link(&s, &j("a/zeiger"), "x.txt").await.unwrap();
    assert_eq!(s.read_link(j("a/zeiger")).await.unwrap(), "x.txt", "Reihenfolge beim Anlegen der Verknüpfung");

    // Kopieren behält Inhalt, Rechte und Verknüpfungen; ein zweites Mal gibt „(Kopie)“, nie wird überschrieben
    remote::copy(l, &[j("a")], &j("b")).await.unwrap();
    remote::copy(l, &[j("a")], &j("b")).await.unwrap();
    for c in ["b/a", "b/a (Kopie)"] {
        assert_eq!(read(&s, &j(&format!("{c}/x.txt"))).await, b"hallo\n");
        assert_eq!(s.metadata(j(&format!("{c}/tief/y.sh"))).await.unwrap().permissions.unwrap() & 0o777, 0o750);
        assert_eq!(s.read_link(j(&format!("{c}/zeiger"))).await.unwrap(), "x.txt");
    }
    remote::copy(l, &[j("a/x.txt")], &j("a")).await.unwrap();
    assert_eq!(read(&s, &j("a/x (Kopie).txt")).await, b"hallo\n");
    let e = remote::copy(l, &[j("a")], &j("a/tief")).await.unwrap_err().to_string();
    assert!(e.contains("sich selbst"), "{e}");

    // Verschieben: nichts wird überschrieben, und bei einem Konflikt bleibt alles, wie es war
    remote::move_to(l, &[j("a/x (Kopie).txt")], &j("b")).await.unwrap();
    assert!(!s.try_exists(j("a/x (Kopie).txt")).await.unwrap() && s.try_exists(j("b/x (Kopie).txt")).await.unwrap());
    write(&s, &j("a/neu"), b"1", 0o644).await;
    let e = remote::move_to(l, &[j("a/neu"), j("a/x.txt")], &j("b/a")).await.unwrap_err().to_string();
    assert!(e.contains("„x.txt“") && !e.contains("neu"), "{e}");
    assert!(s.try_exists(j("a/neu")).await.unwrap() && !s.try_exists(j("b/a/neu")).await.unwrap());
    let e = remote::move_to(l, &[j("a")], &j("a/tief")).await.unwrap_err().to_string();
    assert!(e.contains("sich selbst"), "{e}");
    // Über Festplatten hinweg (Home liegt im Container nicht auf /dev/shm)
    remote::move_to(l, &[j("a/neu")], "/dev/shm").await.unwrap();
    assert_eq!(read(&s, "/dev/shm/neu").await, b"1");
    remote::move_to(l, &["/dev/shm/neu".to_string()], &base).await.unwrap();
    assert!(s.try_exists(j("neu")).await.unwrap() && !s.try_exists("/dev/shm/neu").await.unwrap());

    // Texteditor: Windows-Zeilenenden bleiben, Rechte bleiben, Verknüpfungen bleiben Verknüpfungen
    write(&s, &j("t.txt"), b"eins\r\nzwei\r\n", 0o600).await;
    remote::make_link(&s, &j("t-link"), "t.txt").await.unwrap();
    let t = remote::load_text(l, &j("t-link")).await.unwrap();
    assert_eq!((t.path.as_str(), t.text.as_str(), t.crlf), (j("t.txt").as_str(), "eins\nzwei\n", true));
    assert!(!remote::changed(l, &t.path, t.stamp).await.unwrap());
    let stamp = remote::save_text(l, &t.path, "eins\ndrei\n", t.crlf).await.unwrap();
    assert_eq!(read(&s, &j("t.txt")).await, b"eins\r\ndrei\r\n");
    assert_eq!(s.metadata(j("t.txt")).await.unwrap().permissions.unwrap() & 0o777, 0o600);
    assert_eq!(s.read_link(j("t-link")).await.unwrap(), "t.txt");
    assert!(!remote::changed(l, &t.path, stamp).await.unwrap());
    write(&s, &j("t.txt"), b"von woanders", 0o600).await;
    assert!(remote::changed(l, &t.path, stamp).await.unwrap());
    assert!(sftp::list(&s, &base).await.unwrap().1.iter().all(|e| !e.name.ends_with(".rustrack")), "Zwischendatei liegen geblieben");
    write(&s, &j("bild.png"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR", 0o644).await;
    let e = remote::load_text(l, &j("bild.png")).await.err().unwrap().to_string();
    assert!(e.contains("keine Textdatei"), "{e}");
    write(&s, &j("latin1.txt"), b"Gr\xfc\xdfe", 0o644).await;
    assert!(remote::load_text(l, &j("latin1.txt")).await.err().unwrap().to_string().contains("UTF-8"));
    // Darf man die Datei ändern, aber im Ordner nichts anlegen, wird direkt geschrieben
    s.set_metadata(j("b"), Metadata { permissions: Some(0o555), ..Metadata::empty() }).await.unwrap();
    remote::save_text(l, &j("b/x (Kopie).txt"), "direkt\n", false).await.unwrap();
    assert_eq!(read(&s, &j("b/x (Kopie).txt")).await, b"direkt\n");
    s.set_metadata(j("b"), Metadata { permissions: Some(0o755), ..Metadata::empty() }).await.unwrap();

    // Festplatten
    let disks = remote::disks(l).await.unwrap();
    assert!(!disks.is_empty() && disks.iter().all(|d| d.size > 0 && d.free <= d.size), "{disks:?}");

    // Entpacken: braucht Befehle; fehlt das Programm, sagt die Meldung, was zu installieren ist
    if remote::can_run(l) {
        exec(l.ssh(), &format!("cd {} && tar czf welt.tar.gz a", quote(&base)), b"").await.unwrap().ok().unwrap();
        assert_eq!(remote::extract(l, &j("welt.tar.gz")).await.unwrap(), j("welt"));
        assert_eq!(remote::extract(l, &j("welt.tar.gz")).await.unwrap(), j("welt (2)"));
        assert_eq!(read(&s, &j("welt/a/x.txt")).await, b"hallo\n");
        write(&s, &j("kaputt.tar.gz"), b"kein archiv", 0o644).await;
        assert!(remote::extract(l, &j("kaputt.tar.gz")).await.unwrap_err().to_string().contains("Entpacken fehlgeschlagen"));
        assert!(!s.try_exists(j("kaputt")).await.unwrap(), "halber Ordner liegen geblieben");
        // ZIP: Im Testserver gibt es kein unzip, aber python3. Ein „../“ im Archiv bleibt im Zielordner.
        let zip = "import zipfile; z = zipfile.ZipFile('w.zip', 'w'); z.writestr('in/a.txt', 'zip'); z.writestr('../boese.txt', 'x'); z.close()";
        exec(l.ssh(), &format!("cd {} && python3 -c {}", quote(&base), quote(zip)), b"").await.unwrap().ok().unwrap();
        assert_eq!(remote::extract(l, &j("w.zip")).await.unwrap(), j("w"));
        assert_eq!(read(&s, &j("w/in/a.txt")).await, b"zip");
        assert!(!s.try_exists(sftp::join(&home, "boese.txt")).await.unwrap() && !s.try_exists(j("boese.txt")).await.unwrap());
        // Für RAR fehlt jedes Programm: Die Meldung sagt, was zu installieren ist, und es bleibt kein leerer Ordner
        write(&s, &j("spiel.rar"), b"Rar!\x1a\x07\x00", 0o644).await;
        let e = remote::extract(l, &j("spiel.rar")).await.unwrap_err().to_string();
        assert!(e.contains("apt install unrar"), "{e}");
        assert!(!s.try_exists(j("spiel")).await.unwrap());
    } else {
        write(&s, &j("p.zip"), b"PK", 0o644).await;
        assert!(remote::extract(l, &j("p.zip")).await.unwrap_err().to_string().contains("Konsole"));
    }
    sftp::delete(&s, &base).await.unwrap();
}

async fn parts(s: &SftpSession, home: &str) -> Vec<sftp::Entry> {
    sftp::list(s, home).await.unwrap().1.into_iter().filter(|e| e.name.ends_with(".teil")).collect()
}

/// Lädt hoch und bricht ab, sobald `limit` Bytes unterwegs sind.
async fn upload_until(s: &SftpSession, file: &Path, home: &str, limit: u64) -> String {
    let p = sftp::Progress::default();
    let files = [file.to_path_buf()];
    let stop = async {
        while p.done.load(Ordering::Relaxed) < limit {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        p.cancel.store(true, Ordering::Relaxed);
        std::future::pending::<()>().await
    };
    tokio::select! { r = sftp::upload(s, &files, home, &p) => r.unwrap_err().to_string(), () = stop => unreachable!() }
}

/// Abbrechen und fortsetzen, ohne dass die vorhandene Datei vorher leidet
async fn resume(l: &Link, s: &SftpSession, dir: &Path, home: &str, big: &[u8]) {
    let (file, remote) = (dir.join("welt.zip"), sftp::join(home, "welt.zip"));
    let big = big.repeat(10);
    std::fs::write(&file, &big).unwrap();
    s.write(remote.as_str(), b"alt").await.unwrap();
    s.set_metadata(remote.as_str(), Metadata { permissions: Some(0o750), ..Metadata::empty() }).await.unwrap();
    let files = [file.clone()];
    let up = async || {
        let p = sftp::Progress::default();
        sftp::upload(s, &files, home, &p).await.unwrap();
        p.resumed.load(Ordering::Relaxed)
    };
    let same = async || std::fs::read(&file).unwrap() == s.read(remote.as_str()).await.unwrap();

    let e = upload_until(s, &file, home, 60_000_000).await;
    assert!(e.contains("abgebrochen") && e.contains(".teil"), "{e}");
    assert_eq!(s.read(remote.as_str()).await.unwrap(), b"alt", "die alte Datei bleibt bis zum Schluss");
    let part = parts(s, home).await.remove(0);
    assert!(part.size > 8 << 20 && part.size < big.len() as u64 && part.mode == 0o750, "{part:?}");
    assert_eq!(up().await, part.size);
    assert!(same().await && parts(s, home).await.is_empty());
    assert_eq!(s.metadata(remote.as_str()).await.unwrap().permissions.unwrap() & 0o7777, 0o750, "Rechte bleiben");

    // Beschädigter Rest: lieber von vorn
    upload_until(s, &file, home, 60_000_000).await;
    let part = sftp::join(home, &parts(s, home).await[0].name);
    let mut f = s.open_with_flags(part.as_str(), OpenFlags::WRITE).await.unwrap();
    f.seek(SeekFrom::End(-10)).await.unwrap();
    f.write_all(&[0; 10]).await.unwrap();
    f.shutdown().await.unwrap();
    assert_eq!(up().await, 0);
    assert!(same().await);

    // Die Datei wurde zwischendurch geändert: nicht an der alten Fassung weiterschreiben
    upload_until(s, &file, home, 60_000_000).await;
    let mut other = big.clone();
    other[5] ^= 1;
    std::fs::write(&file, &other).unwrap();
    assert_eq!(up().await, 0);
    assert!(same().await);
    for p in parts(s, home).await {
        s.remove_file(sftp::join(home, &p.name)).await.unwrap();
    }

    // Verknüpfungen bleiben welche
    let link = sftp::join(home, "link.zip");
    s.symlink(remote.as_str(), link.as_str()).await.unwrap();
    std::fs::write(dir.join("link.zip"), b"durch die Verknuepfung").unwrap();
    sftp::upload(s, &[dir.join("link.zip")], home, &Default::default()).await.unwrap();
    assert!(s.symlink_metadata(link.as_str()).await.unwrap().file_type().is_symlink());
    assert_eq!(s.read(remote.as_str()).await.unwrap(), b"durch die Verknuepfung");
    s.remove_file(link.as_str()).await.unwrap();
    s.remove_file(remote.as_str()).await.unwrap();

    // Zu wenig Platz: gar nicht erst anfangen
    let free = s.fs_info("/dev/shm").await.unwrap().unwrap();
    let free = free.blocks_avail * free.fragment_size;
    if free < big.len() as u64 {
        let e = sftp::upload(s, &files, "/dev/shm", &Default::default()).await.unwrap_err().to_string();
        assert!(e.contains("zu wenig Platz"), "{e}");
        assert!(!s.try_exists("/dev/shm/welt.zip").await.unwrap() && parts(s, "/dev/shm").await.is_empty());
    } else {
        panic!("/dev/shm ist größer als gedacht: {free}");
    }
    assert!(l.sftp().await.is_ok());
}

/// Eine wirklich große Datei mit zwei Abrissen der SSH-Verbindung. Nur von Hand:
/// RUSTRACK_BIG_FILE, RUSTRACK_BIG_TO, RUSTRACK_BIG_BOX (Container), RUSTRACK_BIG_HOST (Fingerprint), RUSTRACK_TEST_PORT
#[tokio::test(flavor = "multi_thread")]
#[ignore = "braucht eine große Datei und viel Platz"]
async fn big_upload() {
    let Ok(file) = std::env::var("RUSTRACK_BIG_FILE").map(PathBuf::from) else { return };
    let var = |n: &str| std::env::var(n).unwrap();
    let (to, host_box, fp) = (var("RUSTRACK_BIG_TO"), var("RUSTRACK_BIG_BOX"), var("RUSTRACK_BIG_HOST"));
    let size = std::fs::metadata(&file).unwrap().len();
    for cut in [Some(size / 50), Some(size / 10), None] {
        let (_c, mut rx) = open("alex", "test1234", Mode::Agentless, Some(&fp));
        let l = ready(&mut rx).await;
        let s = l.transfer().await.unwrap();
        let p = sftp::Progress::default();
        let files = [file.clone()];
        let start = std::time::Instant::now();
        let watch = async {
            let mut next = 0;
            let mut cut = cut;
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let done = p.done.load(Ordering::Relaxed);
                if done >= next {
                    println!("{:>4.0} s  {:>4} GB von {} GB", start.elapsed().as_secs_f64(), done / 1_000_000_000, size / 1_000_000_000);
                    next = done + 10_000_000_000;
                }
                if cut.is_some_and(|c| done >= c) {
                    cut = None;
                    println!("Verbindung wird gekappt");
                    let ok = std::process::Command::new("docker").args(["exec", &host_box, "pkill", "-KILL", "-f", "^sshd-session"]).status().unwrap();
                    assert!(ok.success());
                }
            }
        };
        let r = tokio::select! { r = sftp::upload(&s, &files, &to, &p) => r, () = watch => unreachable!() };
        let (done, resumed) = (p.done.load(Ordering::Relaxed), p.resumed.load(Ordering::Relaxed));
        println!("fortgesetzt ab {resumed}, {:.0} MB/s, Ergebnis: {r:?}", (done - resumed) as f64 / 1e6 / start.elapsed().as_secs_f64());
        assert_eq!(r.is_ok(), cut.is_none());
    }
}

/// Nur messen, ohne Abriss: wie `big_upload`, RUSTRACK_BIG_TO darf mehrere Ziele mit Komma nennen
#[tokio::test(flavor = "multi_thread")]
#[ignore = "Messung von Hand"]
async fn upload_speed() {
    let Ok(file) = std::env::var("RUSTRACK_BIG_FILE").map(PathBuf::from) else { return };
    let (_c, mut rx) = open("alex", "test1234", Mode::Agentless, Some(&std::env::var("RUSTRACK_BIG_HOST").unwrap()));
    let l = ready(&mut rx).await;
    let size = std::fs::metadata(&file).unwrap().len() as f64 / 1e6;
    for to in std::env::var("RUSTRACK_BIG_TO").unwrap().split(',') {
        let s = l.transfer().await.unwrap();
        let start = std::time::Instant::now();
        sftp::upload(&s, &[file.clone()], to, &Default::default()).await.unwrap();
        println!("{to}: {:.0} MB/s", size / start.elapsed().as_secs_f64());
        s.remove_file(sftp::join(to, file.file_name().unwrap().to_str().unwrap())).await.unwrap();
    }
}
