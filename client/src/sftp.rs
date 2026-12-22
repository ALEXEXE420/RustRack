//! Dateien auf dem Server: auflisten, übertragen, löschen. Läuft als der angemeldete Linux-User, Linux prüft also die Rechte.

use crate::format;
use anyhow::{Context, Result, bail};
use russh_sftp::client::SftpSession;
use russh_sftp::client::fs::Metadata;
use russh_sftp::protocol::OpenFlags;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub link: bool,
    pub size: u64,
    /// Sekunden seit 1970
    pub mtime: i64,
    pub mode: u32,
}

pub fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

pub fn parent(path: &str) -> String {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((p, _)) => p.into(),
    }
}

pub async fn list(s: &SftpSession, path: &str) -> Result<(String, Vec<Entry>)> {
    let path = s.canonicalize(path).await.with_context(|| path.to_string())?.to_string();
    let mut out = Vec::new();
    for e in s.read_dir(path.as_str()).await.with_context(|| path.clone())? {
        let m = e.metadata();
        let name = e.file_name().to_string();
        if name == "." || name == ".." {
            continue;
        }
        let link = e.file_type().is_symlink();
        // Bei Verknüpfungen zählt, wohin sie zeigen
        let target = if link { s.metadata(join(&path, &name)).await.ok() } else { None };
        let m = target.unwrap_or(m);
        out.push(Entry {
            dir: m.file_type().is_dir(),
            link,
            size: m.size.unwrap_or(0),
            mtime: m.mtime.unwrap_or(0).into(),
            mode: m.permissions.unwrap_or(0) & 0o7777,
            name,
        });
    }
    out.sort_by_key(|e| (!e.dir, e.name.to_lowercase()));
    Ok((path, out))
}

/// Stand einer laufenden Übertragung
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    /// Davon lag schon auf dem Server, zählt also nicht für das Tempo
    pub resumed: AtomicU64,
    pub file: Mutex<String>,
    pub cancel: AtomicBool,
}

impl Progress {
    fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) { bail!("Übertragung abgebrochen.") } else { Ok(()) }
    }
}

async fn pump(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin, p: &Progress) -> Result<()> {
    let mut buf = vec![0; 256 * 1024];
    loop {
        p.check()?;
        let n = from.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n]).await?;
        p.done.fetch_add(n as u64, Ordering::Relaxed);
    }
    to.flush().await?;
    to.shutdown().await?;
    Ok(())
}

/// Dateiname vom Server, wie er auf diesem Rechner stehen darf. Unter Linux sind auch „\“ und „:“ erlaubt; unter Windows könnte
/// ein solcher Name aus dem Zielordner hinausführen.
pub fn local_name(name: &str) -> String {
    let mut s: String = name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    s.truncate(s.trim_end_matches(['.', ' ']).len());
    let stem = s.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.chars().count() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_numeric()));
    if s.is_empty() || device { format!("_{s}") } else { s }
}

pub async fn download(s: &SftpSession, files: &[(String, Entry)], to: &Path, p: &Progress) -> Result<()> {
    // Erst alles auflisten: So stimmt die Gesamtgröße
    let mut todo: Vec<(String, PathBuf, u64)> = vec![];
    let mut stack: Vec<(String, Entry, PathBuf)> = files.iter().map(|(path, e)| (path.clone(), e.clone(), to.join(local_name(&e.name)))).collect();
    while let Some((path, e, local)) = stack.pop() {
        p.check()?;
        if e.dir {
            tokio::fs::create_dir_all(&local).await.with_context(|| local.display().to_string())?;
            let (_, inner) = list(s, &path).await?;
            for i in inner {
                // Verknüpfte Ordner auslassen: Sie könnten im Kreis führen
                if i.link && i.dir {
                    continue;
                }
                let next = local.join(local_name(&i.name));
                stack.push((join(&path, &i.name), i, next));
            }
        } else {
            p.total.fetch_add(e.size, Ordering::Relaxed);
            todo.push((path, local, e.size));
        }
    }
    for (path, local, _) in todo {
        *p.file.lock().unwrap() = path.clone();
        // Unter anderem Namen laden: Eine abgebrochene Übertragung hinterlässt keine halbe Datei, die fertig aussieht
        let mut part = local.clone().into_os_string();
        part.push(".teil");
        let from = s.open(path.as_str()).await.with_context(|| path.clone())?;
        let r = async {
            pump(from, tokio::fs::File::create(&part).await?, p).await?;
            tokio::fs::rename(&part, &local).await?;
            Ok::<_, anyhow::Error>(())
        };
        if let Err(e) = r.await {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e.context(path));
        }
    }
    Ok(())
}

/// Ab dieser Größe bleibt ein abgebrochener Upload zum Fortsetzen liegen.
const RESUMABLE: u64 = 8 << 20;
/// So oft muss der Server das Geschriebene wirklich auf die Platte bringen. Sonst staut sich bei großen Dateien alles am Ende.
const SYNC_EVERY: u64 = 1 << 30;
const TAIL: u64 = 1 << 20;

struct Upload {
    local: PathBuf,
    remote: String,
    size: u64,
    /// Name, unter dem die Datei bis zum Schluss liegt. Größe und Änderungszeit stecken darin: Eine andere Fassung bekommt
    /// einen anderen Namen und setzt deshalb nie auf der falschen auf.
    part: String,
    /// So viel liegt davon schon auf dem Server
    have: u64,
}

fn part_name(remote: &str, size: u64, modified: u128) -> String {
    // FNV-1a: bleibt anders als der Hasher von Rust in jeder Version gleich
    let id = format!("{size}/{modified}").bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193));
    let (dir, name) = remote.rsplit_once('/').unwrap_or(("", remote));
    // Linux erlaubt 255 Bytes je Name
    let cut = (0..=name.len().min(240)).rev().find(|i| name.is_char_boundary(*i)).unwrap_or(0);
    format!("{dir}/{}.{id:08x}.teil", &name[..cut])
}

fn modified(m: &std::fs::Metadata) -> u128 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
}

/// Stimmen die letzten Bytes vor `end` auf beiden Seiten überein?
async fn same_tail(s: &SftpSession, u: &Upload, end: u64) -> Result<bool> {
    let start = end.saturating_sub(TAIL);
    let (mut a, mut b) = (vec![0; (end - start) as usize], vec![0; (end - start) as usize]);
    let mut local = tokio::fs::File::open(&u.local).await?;
    local.seek(SeekFrom::Start(start)).await?;
    local.read_exact(&mut a).await?;
    let mut remote = s.open(u.part.as_str()).await?;
    remote.seek(SeekFrom::Start(start)).await?;
    remote.read_exact(&mut b).await?;
    Ok(a == b)
}

/// Ab wo es weitergeht. Nach einem Absturz des Servers kann das Ende fehlen, dann zählt der Stand davor.
async fn resume_at(s: &SftpSession, u: &Upload) -> u64 {
    for end in [u.have, u.have.saturating_sub(2 * SYNC_EVERY)] {
        if end > 0 && same_tail(s, u, end).await.unwrap_or(false) {
            return end;
        }
    }
    0
}

/// Prüft vorher den Platz, setzt abgebrochene Uploads fort und ersetzt eine vorhandene Datei erst, wenn die neue vollständig ist.
pub async fn upload(s: &SftpSession, files: &[PathBuf], to: &str, p: &Progress) -> Result<()> {
    let mut todo: Vec<Upload> = vec![];
    let mut stack: Vec<(PathBuf, String)> = vec![];
    for f in files {
        let name = f.file_name().and_then(|n| n.to_str()).with_context(|| format!("{} hat keinen gültigen Namen", f.display()))?;
        stack.push((f.clone(), join(to, name)));
    }
    let mut dirs = vec![];
    while let Some((local, remote)) = stack.pop() {
        p.check()?;
        let m = tokio::fs::symlink_metadata(&local).await.with_context(|| local.display().to_string())?;
        if m.is_dir() {
            let mut dir = tokio::fs::read_dir(&local).await?;
            while let Some(e) = dir.next_entry().await? {
                let name = e.file_name().into_string().map_err(|n| anyhow::anyhow!("ungültiger Dateiname: {n:?}"))?;
                stack.push((e.path(), join(&remote, &name)));
            }
            dirs.push(remote);
        } else if m.is_file() {
            let part = part_name(&remote, m.len(), modified(&m));
            let have = if m.len() >= RESUMABLE { s.metadata(part.as_str()).await.ok().and_then(|m| m.size).unwrap_or(0) } else { 0 };
            p.total.fetch_add(m.len(), Ordering::Relaxed);
            todo.push(Upload { local, remote, size: m.len(), part, have: if have > m.len() { 0 } else { have } });
        }
    }
    // Manche Server geben den Platz nicht an, dann geht es ohne Prüfung los
    if let Ok(Some(fs)) = s.fs_info(to).await {
        let free = fs.blocks_avail.saturating_mul(fs.fragment_size);
        let need: u64 = todo.iter().map(|u| u.size - u.have).sum();
        if need > free {
            bail!(
                "Auf dem Server ist zu wenig Platz: {} werden noch gebraucht, frei sind {}. Es wurde nichts hochgeladen.",
                format::bytes(need),
                format::bytes(free)
            );
        }
    }
    for d in dirs {
        if !s.try_exists(d.as_str()).await? {
            s.create_dir(d.as_str()).await.with_context(|| d.clone())?;
        }
    }
    for u in todo {
        *p.file.lock().unwrap() = u.remote.clone();
        if let Err(e) = upload_one(s, &u, p).await {
            if u.size < RESUMABLE {
                let _ = s.remove_file(u.part.as_str()).await;
                return Err(e.context(u.remote));
            }
            let part = u.part.rsplit('/').next().unwrap_or_default();
            let why = format!("{e:#}").replace("session closed", "Die Verbindung zum Server ist abgerissen");
            bail!("{}: {}. Das schon Hochgeladene liegt als „{part}“ auf dem Server. Lade dieselbe Datei noch einmal in diesen Ordner hoch, dann geht es dort weiter.", u.remote, why.trim_end_matches('.'));
        }
    }
    Ok(())
}

async fn upload_one(s: &SftpSession, u: &Upload, p: &Progress) -> Result<()> {
    // Eine Verknüpfung bleibt bestehen, ersetzt wird ihr Ziel
    let link = s.symlink_metadata(u.remote.as_str()).await.is_ok_and(|m| m.file_type().is_symlink());
    let target = if link { s.canonicalize(u.remote.as_str()).await?.to_string() } else { u.remote.clone() };
    let old = s.metadata(target.as_str()).await.ok();
    if old.as_ref().is_some_and(|m| !m.file_type().is_file()) {
        bail!("Dort liegt schon ein Ordner oder etwas anderes mit diesem Namen.");
    }

    let at = if u.have > 0 { resume_at(s, u).await } else { 0 };
    let flags = OpenFlags::WRITE | OpenFlags::CREATE;
    let mut to = s.open_with_flags(u.part.as_str(), if at == 0 { flags | OpenFlags::TRUNCATE } else { flags }).await?;
    let mode = old.as_ref().and_then(|m| m.permissions).map(|m| Metadata { permissions: Some(m & 0o777), ..Metadata::empty() });
    if let Some(m) = &mode {
        // sofort, damit eine geschützte Datei auch während des Hochladens geschützt ist
        to.set_metadata(m.clone()).await?;
    }
    let mut from = tokio::fs::File::open(&u.local).await?;
    let before = from.metadata().await?;
    from.seek(SeekFrom::Start(at)).await?;
    to.seek(SeekFrom::Start(at)).await?;
    p.done.fetch_add(at, Ordering::Relaxed);
    p.resumed.fetch_add(at, Ordering::Relaxed);

    let mut buf = vec![0; 256 * 1024];
    let (mut done, mut synced) = (at, at);
    loop {
        p.check()?;
        let n = from.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n]).await?;
        done += n as u64;
        p.done.fetch_add(n as u64, Ordering::Relaxed);
        if done - synced >= SYNC_EVERY {
            to.flush().await?; // wartet auf alle Bestätigungen und auf die Platte
            synced = done;
        }
    }
    to.flush().await?;
    to.shutdown().await?;

    let after = tokio::fs::metadata(&u.local).await?;
    if done != u.size || (after.len(), modified(&after)) != (before.len(), modified(&before)) {
        bail!("Die Datei wurde während des Hochladens verändert.");
    }
    if s.metadata(u.part.as_str()).await?.size != Some(u.size) {
        bail!("Auf dem Server kam nicht alles an.");
    }
    if let (Some(old), Some(mode)) = (&old, mode) {
        // Den Besitzer behalten kann nur root; sonst gehört die neue Datei dem, der sie hochlädt
        if old.uid.is_some() && s.set_metadata(u.part.as_str(), Metadata { uid: old.uid, gid: old.gid, ..Metadata::empty() }).await.is_ok() {
            s.set_metadata(u.part.as_str(), mode).await?;
        }
    }
    if !s.posix_rename(u.part.as_str(), target.as_str()).await? {
        if old.is_some() {
            s.remove_file(target.as_str()).await?;
        }
        s.rename(u.part.as_str(), target.as_str()).await?;
    }
    Ok(())
}

/// Löscht auch Ordner mit Inhalt. Verknüpfungen werden selbst gelöscht, nie ihr Ziel.
pub async fn delete(s: &SftpSession, path: &str) -> Result<()> {
    let m = s.symlink_metadata(path).await.with_context(|| path.to_string())?;
    if !m.file_type().is_dir() {
        return s.remove_file(path).await.with_context(|| path.to_string());
    }
    let mut dirs = vec![path.to_string()];
    let mut i = 0;
    while i < dirs.len() {
        let dir = dirs[i].clone();
        for e in s.read_dir(dir.as_str()).await.with_context(|| dir.clone())? {
            let name = e.file_name().to_string();
            if name == "." || name == ".." {
                continue;
            }
            let full = join(&dir, &name);
            if e.file_type().is_dir() {
                dirs.push(full);
            } else {
                s.remove_file(full.as_str()).await.with_context(|| full.clone())?;
            }
        }
        i += 1;
    }
    for d in dirs.iter().rev() {
        s.remove_dir(d.as_str()).await.with_context(|| d.clone())?;
    }
    Ok(())
}

pub async fn read_text(s: &SftpSession, path: &str, max: u64) -> Result<String> {
    let f = s.open(path).await.with_context(|| path.to_string())?;
    let mut data = vec![];
    f.take(max + 1).read_to_end(&mut data).await?;
    let cut = data.len() as u64 > max;
    data.truncate(max as usize);
    let text = String::from_utf8_lossy(&data).into_owned();
    Ok(if cut { text + "\n[gekürzt]" } else { text })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_names_cannot_leave_the_folder() {
        assert_eq!(local_name("normal.txt"), "normal.txt");
        assert_eq!(local_name(r"..\..\evil.exe"), ".._.._evil.exe");
        assert_eq!(local_name("a:b"), "a_b");
        assert_eq!(local_name(".."), "_");
        assert_eq!(local_name("nul.txt"), "_nul.txt");
        assert_eq!(local_name("COM1"), "_COM1");
        assert_eq!(local_name("ende. "), "ende");
        assert_eq!(local_name("Grüße 🎮.zip"), "Grüße 🎮.zip");
    }

    #[test]
    fn unfinished_uploads_have_their_own_name() {
        let a = part_name("/srv/spiel.zip", 10, 5);
        assert!(a.starts_with("/srv/spiel.zip.") && a.ends_with(".teil"), "{a}");
        assert_eq!(a, part_name("/srv/spiel.zip", 10, 5));
        assert!(a != part_name("/srv/spiel.zip", 11, 5) && a != part_name("/srv/spiel.zip", 10, 6));
        let long = part_name(&format!("/{}", "ä".repeat(127)), 1, 1);
        assert!(long.len() <= 256 && long.ends_with(".teil"), "{}", long.len());
    }

    #[test]
    fn remote_paths() {
        assert_eq!((join("/", "a"), join("/a/", "b")), ("/a".into(), "/a/b".into()));
        assert_eq!((parent("/a/b"), parent("/a"), parent("/")), ("/a".into(), "/".into(), "/".into()));
    }
}
