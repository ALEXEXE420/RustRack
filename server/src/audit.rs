//! Protokoll aller Aktionen: wer hat wann was gemacht. Steht im Journal (`journalctl -u rustrack-agent`) und in einer Datei,
//! die Admins im Client ansehen.

use rustrack_shared::protocol::{AuditEntry, encode};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;

const FILE: &str = "/var/lib/rustrack/audit.log";
const OLD: &str = "/var/lib/rustrack/audit.log.1";
const MAX: u64 = 4 * 1024 * 1024;
static LOCK: Mutex<()> = Mutex::new(());

pub fn log(user: &str, action: &str, error: Option<&str>) {
    match error {
        None => eprintln!("AUDIT user={user:?} aktion={action:?} ergebnis=ok"),
        Some(e) => eprintln!("AUDIT user={user:?} aktion={action:?} ergebnis=abgelehnt grund={e:?}"),
    }
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let error = error.map(|e| e.chars().take(2000).collect());
    // Gekürzt, damit niemand mit riesigen Anfragen ältere Einträge aus dem Protokoll verdrängt
    let entry = AuditEntry { time, user: user.into(), action: action.chars().take(1000).collect(), error };
    let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if std::fs::metadata(FILE).is_ok_and(|m| m.len() > MAX) {
        let _ = std::fs::rename(FILE, OLD);
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(FILE);
    if let Err(e) = file.and_then(|mut f| f.write_all(encode(&entry).as_bytes())) {
        eprintln!("Protokoll nicht geschrieben: {e}");
    }
}

/// Die letzten Einträge, der neueste zuerst.
pub fn recent() -> Vec<AuditEntry> {
    let text = [OLD, FILE].iter().filter_map(|f| std::fs::read_to_string(f).ok()).collect::<String>();
    text.lines().rev().take(500).filter_map(|l| serde_json::from_str(l).ok()).collect()
}
