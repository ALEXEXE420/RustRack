//! Datei-Befehle, die SFTP nicht kennt (Kopieren, Entpacken, Festplatten), laufen als kurze Shell-Befehle über SSH,
//! als der angemeldete Linux-User. Linux prüft also die Rechte, genau wie bei SFTP.

use crate::connect::{exec, quote};
use crate::link::Link;
use crate::sftp::{join, parent};
use anyhow::{Context, Result, bail};
use russh_sftp::client::SftpSession;
use russh_sftp::client::fs::Metadata;
use russh_sftp::protocol::OpenFlags;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Größte Datei für den Texteditor
pub const MAX_TEXT: u64 = 5 << 20;

fn name_of(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

/// Ob `inner` derselbe Pfad wie `outer` ist oder darin liegt
fn inside(inner: &str, outer: &str) -> bool {
    let outer = outer.trim_end_matches('/');
    inner == outer || inner.starts_with(&format!("{outer}/")) || outer.is_empty()
}

/// „bild.png“ wird zu „bild (Kopie).png“, „bild (Kopie 2).png“ …
pub fn copy_name(name: &str, n: u32, dir: bool) -> String {
    let tag = if n <= 1 { " (Kopie)".to_string() } else { format!(" (Kopie {n})") };
    let split = if dir { None } else { name.rfind('.').filter(|i| *i > 0) };
    match split {
        Some(i) => format!("{}{tag}{}", &name[..i], &name[i..]),
        None => format!("{name}{tag}"),
    }
}

/// Ob dieser Login Befehle ausführen darf. Accounts ohne Konsole haben eine Shell, die nur Agent und SFTP durchlässt.
pub fn can_run(link: &Link) -> bool {
    link.agent().is_none() || link.rights().console
}

/// Legt die Verknüpfung `link` an, die auf `target` zeigt. OpenSSH erwartet die beiden Pfade vertauscht gegenüber dem
/// SFTP-Entwurf, und fast jeder Linux-Server nutzt OpenSSH.
pub async fn make_link(s: &SftpSession, link: &str, target: &str) -> Result<()> {
    Ok(s.symlink(target, link).await?)
}

/// Kopieren allein über SFTP, für Accounts ohne Befehle. Die Daten gehen dabei einmal zum Client und zurück.
async fn copy_sftp(s: &SftpSession, src: &str, dst: &str) -> Result<()> {
    let mut todo = vec![(src.to_string(), dst.to_string())];
    while let Some((from, to)) = todo.pop() {
        let m = s.symlink_metadata(from.as_str()).await.with_context(|| from.clone())?;
        let mode = Metadata { permissions: m.permissions, ..Metadata::empty() };
        if m.file_type().is_symlink() {
            let target = s.read_link(from.as_str()).await?;
            make_link(s, &to, &target).await.with_context(|| to.clone())?;
        } else if m.file_type().is_dir() {
            s.create_dir(to.as_str()).await.with_context(|| to.clone())?;
            for e in s.read_dir(from.as_str()).await.with_context(|| from.clone())? {
                let name = e.file_name();
                if name != "." && name != ".." {
                    todo.push((join(&from, &name), join(&to, &name)));
                }
            }
            s.set_metadata(to.as_str(), mode).await?;
        } else {
            let mut r = s.open(from.as_str()).await.with_context(|| from.clone())?;
            let mut w = s.open_with_flags(to.as_str(), OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE).await.with_context(|| to.clone())?;
            tokio::io::copy(&mut r, &mut w).await?;
            w.shutdown().await?;
            s.set_metadata(to.as_str(), mode).await?;
        }
    }
    Ok(())
}

async fn exists(s: &SftpSession, path: &str) -> bool {
    s.symlink_metadata(path).await.is_ok()
}

async fn run(link: &Link, command: &str) -> Result<String> {
    if !link.rights().files {
        bail!("Dieser Account hat kein Recht auf Dateien.");
    }
    let r = exec(link.ssh(), command, b"").await?;
    if r.code != 0 {
        let why = if r.err.trim().is_empty() { r.out.trim() } else { r.err.trim() };
        bail!("{}", if why.is_empty() { format!("Der Server meldet Fehler {}.", r.code) } else { why.to_string() });
    }
    Ok(r.out)
}

/// Kopiert Dateien und Ordner (mit Inhalt, Rechten und Zeiten) in `to`. Gibt es den Namen dort schon, bekommt die Kopie
/// „(Kopie)“ angehängt: So wird nie etwas überschrieben.
pub async fn copy(link: &Link, from: &[String], to: &str) -> Result<()> {
    let s = link.sftp().await?;
    for src in from {
        if inside(to, src) {
            bail!("„{}“ lässt sich nicht in sich selbst kopieren.", name_of(src));
        }
        let dir = s.metadata(src.as_str()).await.with_context(|| src.clone())?.file_type().is_dir();
        let name = name_of(src);
        let mut target = join(to, name);
        let mut n = 1;
        while exists(&s, &target).await {
            target = join(to, &copy_name(name, n, dir));
            n += 1;
        }
        if can_run(link) {
            // -R statt -a: Das gibt es auch bei BusyBox; -p behält Rechte und Zeiten
            run(link, &format!("cp -Rp -- {} {}", quote(src), quote(&target))).await?;
        } else {
            copy_sftp(&s, src, &target).await?;
        }
    }
    Ok(())
}

/// Verschiebt in den Ordner `to`. Nichts wird überschrieben: Gibt es einen Namen dort schon, passiert gar nichts.
pub async fn move_to(link: &Link, from: &[String], to: &str) -> Result<()> {
    let s = link.sftp().await?;
    let mut todo = vec![];
    let mut taken = vec![];
    for src in from {
        if parent(src) == to.trim_end_matches('/') || parent(src) == to {
            continue;
        }
        if inside(to, src) {
            bail!("„{}“ lässt sich nicht in sich selbst verschieben.", name_of(src));
        }
        let target = join(to, name_of(src));
        if exists(&s, &target).await {
            taken.push(format!("„{}“", name_of(src)));
        }
        todo.push((src.clone(), target));
    }
    if !taken.is_empty() {
        bail!("Im Zielordner gibt es schon {}. Es wurde nichts verschoben.", taken.join(", "));
    }
    for (src, target) in todo {
        // Über Festplatten hinweg kann SFTP nicht umbenennen, dann kopiert mv und löscht danach
        if s.rename(src.as_str(), target.as_str()).await.is_err() {
            if can_run(link) {
                run(link, &format!("mv -- {} {}", quote(&src), quote(&target))).await?;
            } else {
                copy_sftp(&s, &src, &target).await?;
                crate::sftp::delete(&s, &src).await?;
            }
        }
    }
    Ok(())
}

/// Endungen, die sich entpacken lassen
pub fn archive_kind(name: &str) -> Option<&'static str> {
    let n = name.to_lowercase();
    [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst", ".tgz", ".tar", ".zip", ".rar", ".7z"].into_iter().find(|e| n.ends_with(e) && n.len() > e.len())
}

/// Entpackt in einen neuen Ordner neben dem Archiv, benannt wie das Archiv ohne Endung. Gibt den Ordner zurück.
pub async fn extract(link: &Link, archive: &str) -> Result<String> {
    let name = name_of(archive);
    let Some(ext) = archive_kind(name) else { bail!("„{name}“ ist kein bekanntes Archiv (zip, rar, 7z, tar).") };
    if !can_run(link) {
        bail!("Zum Entpacken braucht dieser Account das Recht auf die Konsole.");
    }
    let s = link.sftp().await?;
    let stem = &name[..name.len() - ext.len()];
    let dir = parent(archive);
    let mut target = join(&dir, stem);
    let mut n = 2;
    while exists(&s, &target).await {
        target = join(&dir, &format!("{stem} ({n})"));
        n += 1;
    }
    let (a, t) = (quote(archive), quote(&target));
    // Mehrere Programme versuchen, je nachdem, was der Server hat. Alle lassen „../“ in Archiven nicht aus dem Ordner.
    let tools = match ext {
        ".zip" => vec![
            format!("unzip -q -n {a} -d {t}; r=$?; [ $r -le 1 ]"),
            format!("python3 -m zipfile -e {a} {t}"),
            format!("bsdtar -xf {a} -C {t}"),
            format!("7z x -y -bd -o{t} {a} >/dev/null"),
        ],
        ".rar" => vec![format!("unrar x -o- -idq {a} {t}/"), format!("7z x -y -bd -o{t} {a} >/dev/null"), format!("bsdtar -xf {a} -C {t}")],
        ".7z" => vec![format!("7z x -y -bd -o{t} {a} >/dev/null"), format!("7zz x -y -bd -o{t} {a} >/dev/null"), format!("bsdtar -xf {a} -C {t}")],
        _ => vec![format!("tar -xf {a} -C {t}"), format!("bsdtar -xf {a} -C {t}")],
    };
    let mut script = String::from("mkdir -- ");
    script += &t;
    script += " || exit 1\n";
    for tool in &tools {
        let program = tool.split_whitespace().next().unwrap_or_default();
        script += &format!("if command -v {program} >/dev/null 2>&1; then if {tool}; then exit 0; else rm -rf -- {t}; exit 1; fi; fi\n");
    }
    // Kein Programm da: den leeren Ordner wieder weg
    script += &format!("rmdir -- {t}; exit 3\n");
    let r = exec(link.ssh(), &script, b"").await?;
    match r.code {
        0 => Ok(target),
        3 => bail!(
            "Zum Entpacken fehlt auf dem Server ein Programm. Installieren mit: {}",
            match ext {
                ".zip" => "sudo apt install unzip",
                ".rar" => "sudo apt install unrar (oder p7zip-full)",
                ".7z" => "sudo apt install p7zip-full",
                _ => "sudo apt install tar",
            }
        ),
        c => {
            let why = r.err.trim();
            bail!("Entpacken fehlgeschlagen{}", if why.is_empty() { format!(" (Fehler {c}).") } else { format!(": {why}") })
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Disk {
    pub mount: String,
    pub source: String,
    pub kind: String,
    pub size: u64,
    pub used: u64,
    pub free: u64,
}

impl Disk {
    pub fn label(&self) -> String {
        if self.mount == "/" { "System (/)".into() } else { self.mount.clone() }
    }
}

const NOT_DISKS: &[&str] = &[
    "tmpfs", "devtmpfs", "squashfs", "efivarfs", "ramfs", "proc", "sysfs", "devpts", "cgroup", "cgroup2", "mqueue", "debugfs",
    "tracefs", "securityfs", "pstore", "bpf", "autofs", "fusectl", "configfs", "hugetlbfs", "nsfs", "binfmt_misc", "rpc_pipefs",
    "shm", "none", "udev", "fuse.snapfuse", "fuse.lxcfs", "fuse.gvfsd-fuse", "fuse.portal",
];
const NOT_MOUNTS: &[&str] = &["/proc", "/sys", "/dev", "/run", "/snap", "/etc", "/boot/efi", "/efi", "/var/lib/docker", "/var/lib/containers"];

/// Liest `df -P -T -k`: die echten Festplatten und Partitionen, jede nur einmal.
pub fn parse_df(text: &str) -> Vec<Disk> {
    let mut all: Vec<Disk> = vec![];
    for line in text.lines().skip(1) {
        let t: Vec<&str> = line.split_whitespace().collect();
        // Spalten: Gerät Typ Größe Belegt Frei Prozent Einhängepunkt; Gerät und Einhängepunkt können Leerzeichen haben
        let Some(i) = (5..t.len()).find(|&i| t[i].ends_with('%') && t[i][..t[i].len() - 1].parse::<u32>().is_ok() && i + 1 < t.len()) else { continue };
        let num = |k: usize| t[k].parse::<u64>().ok().map(|v| v * 1024);
        let (Some(size), Some(used), Some(free)) = (num(i - 3), num(i - 2), num(i - 1)) else { continue };
        let disk = Disk { source: t[..i - 4].join(" "), kind: t[i - 4].to_string(), size, used, free, mount: t[i + 1..].join(" ") };
        let hidden = NOT_DISKS.contains(&disk.kind.as_str())
            || disk.kind == "overlay" && disk.mount != "/"
            || NOT_MOUNTS.iter().any(|m| inside(&disk.mount, m))
            || size == 0;
        if hidden {
            continue;
        }
        // Dieselbe Platte an mehreren Stellen eingehängt: einmal zählen, unter dem kürzesten Pfad
        match all.iter_mut().find(|d| d.source == disk.source) {
            Some(d) if disk.mount.len() < d.mount.len() => *d = disk,
            Some(_) => {}
            None => all.push(disk),
        }
    }
    all.sort_by(|a, b| (a.mount != "/", &a.mount).cmp(&(b.mount != "/", &b.mount)));
    all
}

pub async fn disks(link: &Link) -> Result<Vec<Disk>> {
    if can_run(link) {
        // df meldet Fehler schon, wenn eine einzige Platte nicht lesbar ist; die übrigen Zeilen stimmen trotzdem
        let r = exec(link.ssh(), "LC_ALL=C df -P -T -k 2>/dev/null", b"").await?;
        let disks = parse_df(&r.out);
        if !disks.is_empty() {
            return Ok(disks);
        }
    }
    // Sonst wenigstens die Platte, auf der das System liegt, so wie SFTP sie meldet
    let s = link.sftp().await?;
    let Some(v) = s.fs_info("/").await? else { bail!("Der Speicherplatz ließ sich nicht lesen.") };
    let unit = if v.fragment_size > 0 { v.fragment_size } else { v.block_size };
    let size = v.blocks * unit;
    Ok(vec![Disk { mount: "/".into(), source: "Server".into(), kind: "SFTP".into(), size, used: size.saturating_sub(v.blocks_free * unit), free: v.blocks_avail * unit }])
}

/// Eine Textdatei zum Bearbeiten
pub struct Text {
    /// Echter Pfad (Verknüpfungen aufgelöst): Gespeichert wird dort, die Verknüpfung bleibt.
    pub path: String,
    pub text: String,
    pub crlf: bool,
    /// Prüfsumme des Inhalts beim Laden oder Speichern. Größe und Zeit reichen nicht: Die Zeit zählt nur volle Sekunden.
    pub stamp: u64,
}

/// FNV-1a über den Inhalt
fn digest(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

async fn read_all(s: &SftpSession, path: &str) -> Result<Vec<u8>> {
    let mut data = vec![];
    s.open(path).await.with_context(|| path.to_string())?.take(MAX_TEXT + 1).read_to_end(&mut data).await?;
    Ok(data)
}

pub async fn load_text(link: &Link, path: &str) -> Result<Text> {
    let s = link.sftp().await?;
    let path = s.canonicalize(path).await.with_context(|| path.to_string())?;
    let m = s.metadata(path.as_str()).await.with_context(|| path.clone())?;
    if m.file_type().is_dir() {
        bail!("Ein Ordner lässt sich nicht als Text öffnen.");
    }
    if m.size.unwrap_or(0) > MAX_TEXT {
        bail!("Die Datei ist zu groß für den Texteditor (höchstens {}).", crate::format::bytes(MAX_TEXT));
    }
    let data = read_all(&s, &path).await?;
    let stamp = digest(&data);
    if data[..data.len().min(8192)].contains(&0) {
        bail!("„{}“ ist keine Textdatei.", name_of(&path));
    }
    let Ok(text) = String::from_utf8(data) else {
        bail!("„{}“ ist nicht als UTF-8 gespeichert. Damit nichts kaputtgeht, lässt sie sich hier nicht bearbeiten.", name_of(&path))
    };
    let crlf = text.contains("\r\n");
    let text = if crlf { text.replace("\r\n", "\n") } else { text };
    Ok(Text { path, text, crlf, stamp })
}

/// Ob die Datei seit dem Laden auf dem Server geändert wurde
pub async fn changed(link: &Link, path: &str, was: u64) -> Result<bool> {
    let s = link.sftp().await?;
    // Inzwischen gelöscht zählt als geändert: Speichern legt sie dann neu an
    Ok(read_all(&s, path).await.map(|d| digest(&d) != was).unwrap_or(true))
}

/// Speichert sicher: erst in eine neue Datei daneben, dann austauschen. Bricht die Verbindung ab, bleibt die alte Datei
/// heil. Darf man im Ordner nichts anlegen, aber die Datei ändern, wird sie direkt überschrieben.
pub async fn save_text(link: &Link, path: &str, text: &str, crlf: bool) -> Result<u64> {
    let s = link.sftp().await?;
    let data = if crlf { text.replace('\n', "\r\n") } else { text.to_string() };
    let old = s.metadata(path).await.ok();
    let tmp = format!("{path}.{:08x}.rustrack", std::process::id() ^ (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().subsec_nanos()));
    let flags = OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE;
    match s.open_with_flags(tmp.as_str(), flags).await {
        Ok(mut f) => {
            let written = async {
                f.write_all(data.as_bytes()).await?;
                f.flush().await?;
                f.shutdown().await?;
                if let Some(m) = &old {
                    // Besitzer gehen nur als root; die Rechte immer
                    let _ = s.set_metadata(tmp.as_str(), Metadata { uid: m.uid, gid: m.gid, ..Metadata::empty() }).await;
                    s.set_metadata(tmp.as_str(), Metadata { permissions: m.permissions, ..Metadata::empty() }).await?;
                }
                if !s.posix_rename(tmp.as_str(), path).await? {
                    bail!("Die Datei ließ sich nicht ersetzen.");
                }
                anyhow::Ok(())
            }
            .await;
            if written.is_err() {
                let _ = s.remove_file(tmp.as_str()).await;
            }
            written?;
        }
        Err(_) => {
            let mut f = s.open_with_flags(path, OpenFlags::WRITE | OpenFlags::TRUNCATE | OpenFlags::CREATE).await.with_context(|| path.to_string())?;
            f.write_all(data.as_bytes()).await?;
            f.flush().await?;
            f.shutdown().await?;
        }
    }
    Ok(digest(data.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_get_a_new_name() {
        assert_eq!(copy_name("bild.png", 1, false), "bild (Kopie).png");
        assert_eq!(copy_name("bild.png", 3, false), "bild (Kopie 3).png");
        assert_eq!(copy_name(".bashrc", 1, false), ".bashrc (Kopie)");
        assert_eq!(copy_name("welt.v2", 1, true), "welt.v2 (Kopie)");
    }

    #[test]
    fn nothing_moves_into_itself() {
        assert!(inside("/a/b/c", "/a/b") && inside("/a/b", "/a/b/") && inside("/x", "/"));
        assert!(!inside("/a/bc", "/a/b") && !inside("/a", "/a/b"));
    }

    #[test]
    fn archives() {
        assert_eq!(archive_kind("Welt.TAR.GZ"), Some(".tar.gz"));
        assert_eq!(archive_kind("a.zip"), Some(".zip"));
        assert_eq!((archive_kind(".zip"), archive_kind("notes.txt")), (None, None));
    }

    #[test]
    fn only_real_disks_once() {
        let df = "Filesystem     Type     1024-blocks      Used Available Capacity Mounted on
overlay        overlay   1055762868   4824000 998000000       1% /
tmpfs          tmpfs          65536         0     65536       0% /dev
/dev/sdd       ext4      1055762868   4824000 998000000       1% /etc/hosts
G:\\            9p       3300000000 2200000000 1000000000      69% /root/Uploads
G:\\            9p       3300000000 2200000000 1000000000      69% /home/a/Up loads
/dev/sda1      ext4         1000000    500000    500000      50% /mnt/Meine Platte
/dev/nvme0n1p1 vfat          524288      6000    518288       2% /boot/efi
";
        let d = parse_df(df);
        let mounts: Vec<_> = d.iter().map(|d| d.mount.as_str()).collect();
        assert_eq!(mounts, ["/", "/mnt/Meine Platte", "/root/Uploads"]);
        assert_eq!((d[2].source.as_str(), d[2].size, d[1].free), ("G:\\", 3300000000 * 1024, 500000 * 1024));
        assert_eq!(d[0].label(), "System (/)");
    }
}
