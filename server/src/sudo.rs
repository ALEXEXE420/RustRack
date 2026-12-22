//! Freigegebene Dateien mit Root-Rechten starten, ohne dass der Account sudo bekommt.

use rustrack_shared::rights::{Rights, SudoRule};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

const MAX_OUTPUT: usize = 64 * 1024;

/// Datei und alle Ordner darüber gehören root, und niemand sonst darf sie ändern. Schreibrechte aus ACLs zeigt Linux in den
/// Gruppenrechten mit an, sie fallen hier also auch auf. Ohne das könnte der Account ein eigenes Skript unterschieben.
fn trusted(path: &Path) -> Result<(), String> {
    if std::fs::canonicalize(path).ok().as_deref() != Some(path) {
        return Err(format!("{} gibt es nicht, oder es ist eine Verknüpfung.", path.display()));
    }
    for p in path.ancestors() {
        let m = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
        if m.uid() != 0 || m.mode() & 0o022 != 0 {
            return Err(format!("{} gehört nicht root oder ist für andere beschreibbar. Der Admin muss das erst ändern.", p.display()));
        }
    }
    Ok(())
}

fn allowed(rights: &Rights, path: &Path) -> bool {
    let (Some(dir), Some(name)) = (path.parent().and_then(Path::to_str), path.file_name().and_then(|n| n.to_str())) else {
        return false;
    };
    rights.sudo.iter().filter(|s| s.path == dir).any(|s| match &s.rule {
        SudoRule::All => true,
        SudoRule::Files(v) => v.iter().any(|f| f == name),
        SudoRule::Extensions(v) => path.extension().and_then(|e| e.to_str()).is_some_and(|e| v.iter().any(|x| x == e)),
    })
}

fn executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

pub fn list(rights: &Rights) -> Vec<String> {
    let mut all: Vec<String> = rights
        .sudo
        .iter()
        .flat_map(|s| std::fs::read_dir(&s.path).into_iter().flatten().flatten())
        .map(|e| e.path())
        .filter(|p| allowed(rights, p) && executable(p))
        .filter_map(|p| p.to_str().map(Into::into))
        .collect();
    all.sort();
    all.dedup();
    all
}

pub fn run(rights: &Rights, path: &str) -> Result<String, String> {
    let p = Path::new(path);
    if !allowed(rights, p) {
        return Err("Diese Datei ist nicht für dich freigegeben.".into());
    }
    trusted(p)?;
    if !executable(p) {
        return Err("Die Datei ist nicht ausführbar.".into());
    }
    let dir = p.parent().and_then(Path::to_str).unwrap_or("/");
    // Der Pfad kommt als $0 in die Shell und wird dort nicht ausgewertet; systemd ersetzt aber $ und % in Argumenten selbst.
    if path.contains(['$', '%']) {
        return Err("Dateinamen mit $ oder % gehen nicht.".into());
    }
    let mut child = Command::new("systemd-run")
        .args(["--quiet", "--pipe", "--wait", "--collect", "-p", &format!("WorkingDirectory={dir}")])
        .args(["--", "/bin/sh", "-c", "exec \"$0\" 2>&1", path])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    if let Some(mut o) = child.stdout.take() {
        let mut buf = [0; 8192];
        while let Ok(n @ 1..) = o.read(&mut buf) {
            out.extend_from_slice(&buf[..n]);
            if out.len() > 2 * MAX_OUTPUT {
                out.drain(..out.len() - MAX_OUTPUT);
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out[out.len().saturating_sub(MAX_OUTPUT)..]).into_owned();
    if status.success() { Ok(text) } else { Err(format!("Mit Fehler beendet ({status}).\n{text}")) }
}
