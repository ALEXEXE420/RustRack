//! Protokoll aller Aktionen: wer hat wann was gemacht. Es steht in Dateien, die nur root lesen kann, und nur root sieht es im
//! Client. Ins Journal kommt nichts davon: Das dürfen auf vielen Servern auch andere User lesen.

use rustrack_shared::protocol::{AuditEntry, AuditKind, encode};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;

const FILE: &str = "/var/lib/rustrack/audit.log";
/// Befehle stehen für sich: Es sind viele, und sie sollen keine Dateiaktion aus dem Protokoll verdrängen.
const COMMANDS: &str = "/var/lib/rustrack/commands.log";
const MAX: u64 = 4 * 1024 * 1024;
/// So viele Aktionen zeigt der Client.
const SHOWN: usize = 250;
static LOCK: Mutex<()> = Mutex::new(());

pub fn log(kind: AuditKind, user: &str, action: &str, error: Option<&str>) {
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let error = error.map(|e| e.chars().take(2000).collect());
    // Gekürzt, damit niemand mit riesigen Anfragen ältere Einträge aus dem Protokoll verdrängt
    write(&[AuditEntry { time, user: user.into(), action: action.chars().take(2000).collect(), error, via: "RustRack".into(), kind }]);
}

pub fn write(all: &[AuditEntry]) {
    let (commands, others): (Vec<_>, Vec<_>) = all.iter().partition(|e| e.kind == AuditKind::Command);
    for (path, entries) in [(FILE, others), (COMMANDS, commands)] {
        if entries.is_empty() {
            continue;
        }
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX) {
            let _ = std::fs::rename(path, format!("{path}.1"));
        }
        let text: String = entries.into_iter().map(encode).collect();
        let file = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path);
        if let Err(e) = file.and_then(|mut f| f.write_all(text.as_bytes())) {
            eprintln!("Protokoll nicht geschrieben: {e}");
        }
    }
}

/// Die letzten passenden Einträge, der neueste zuerst. Ohne `kind` alles gemischt.
pub fn recent(kind: Option<AuditKind>, search: &str) -> Vec<AuditEntry> {
    let read = |p: String| std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let needle = search.trim().to_lowercase();
    let has = |s: &str| s.to_lowercase().contains(&needle);
    let mut found = vec![];
    for (path, commands) in [(FILE, false), (COMMANDS, true)] {
        if kind.is_some_and(|k| (k == AuditKind::Command) != commands) {
            continue;
        }
        let text = read(format!("{path}.1")) + &read(path.into());
        found.extend(
            text.lines()
                .rev()
                .filter_map(|l| serde_json::from_str::<AuditEntry>(l).ok())
                .filter(|e| kind.is_none_or(|k| k == e.kind) && (needle.is_empty() || has(&e.user) || has(&e.action) || has(&e.via)))
                .take(SHOWN),
        );
    }
    // Was der Kernel mitschreibt, kommt ein paar Sekunden später an
    found.sort_by_key(|e| std::cmp::Reverse(e.time));
    found.truncate(SHOWN);
    found
}
