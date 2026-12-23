//! systemd-Dienste ansehen, steuern und anlegen.

use crate::accounts::{Who, powerful};
use crate::{sys, tasks};
use rustrack_shared::SERVICE_NAME;
use rustrack_shared::rights::Role;
use rustrack_shared::services::{self, Action, Service, Spec, valid_unit};
use std::path::PathBuf;

fn file(unit: &str) -> PathBuf {
    PathBuf::from("/etc/systemd/system").join(unit)
}

pub fn list() -> Result<Vec<Service>, String> {
    let show = sys::run("sh", &["-c", services::SHOW])?;
    let files = sys::run("sh", &["-c", services::FILES])?;
    Ok(services::parse(&show, &files))
}

fn known(unit: &str) -> Result<(), String> {
    if valid_unit(unit) { Ok(()) } else { Err("Dieser Dienstname ist ungültig.".into()) }
}

/// Betrachter sehen alle Protokolle; eine eigene Rolle nur die der Dienste, die sie steuern darf.
pub fn logs(who: &Who, unit: &str) -> Result<String, String> {
    known(unit)?;
    if who.role != Role::Viewer && !who.rights.services.allows(unit) {
        return Err("Keine Berechtigung für das Protokoll dieses Dienstes.".into());
    }
    // Bis Agent 0.5 standen dort alle Aktionen aller Accounts
    if unit == SERVICE_NAME && !who.is_root() {
        return Err("Das Protokoll des RustRack Agents sieht nur root.".into());
    }
    sys::run("journalctl", &["-u", unit, "-n", "300", "-r", "--no-pager", "-o", "short-iso"])
}

pub fn act(who: &Who, unit: &str, action: Action) -> Result<(), String> {
    known(unit)?;
    if !who.rights.services.allows(unit) || (action.autostart() && !who.rights.autostart) {
        return Err("Keine Berechtigung für diesen Dienst.".into());
    }
    if unit == SERVICE_NAME && action != Action::Start && action != Action::Enable {
        return Err("Der RustRack Agent lässt sich nicht über sich selbst anhalten.".into());
    }
    if unit.starts_with("audit") && !who.is_root() {
        return Err("Die Aufzeichnung steuert nur root.".into());
    }
    sys::run("systemctl", &[action.verb(), "--", unit]).map(drop)
}

/// Dienste, die RustRack nicht angelegt hat, sind hier tabu.
pub fn spec(who: &Who, unit: &str) -> Result<Spec, String> {
    known(unit)?;
    if !unit.starts_with(services::PREFIX) {
        return Err("Nur Dienste, die RustRack angelegt hat, lassen sich bearbeiten.".into());
    }
    let text = std::fs::read_to_string(file(unit)).map_err(|_| "Diesen Dienst gibt es nicht.")?;
    let spec = Spec::from_unit(&text).ok_or("Die Dienst-Datei wurde von Hand geändert.")?;
    may_edit(who, &spec)?;
    Ok(spec)
}

/// Wer einen Befehl als ein anderer User eintragen darf, hat dessen Rechte. Das bleibt dem Admin vorbehalten.
fn may_edit(who: &Who, spec: &Spec) -> Result<(), String> {
    if !who.rights.autostart || !who.rights.services.allows(&spec.unit()) {
        return Err("Keine Berechtigung, Autostart zu ändern.".into());
    }
    if !who.rights.accounts && spec.user != who.name {
        return Err("Ohne Admin-Rolle kannst du Dienste nur unter deinem eigenen User laufen lassen.".into());
    }
    Ok(())
}

pub fn save(who: &Who, new: &Spec) -> Result<(), String> {
    new.check()?;
    may_edit(who, new)?;
    // Wer einen Dienst als root anlegt, hat root-Rechte vergeben
    if !who.is_root() && new.user != who.name && powerful(&new.user) {
        return Err(format!("„{}“ hat sudo- oder root-Rechte. Dienste unter diesem User darf nur root anlegen.", new.user));
    }
    let unit = new.unit();
    if file(&unit).exists() {
        spec(who, &unit)?;
    }
    if !tasks::users().values().any(|u| *u == new.user) {
        return Err(format!("Den Linux-User „{}“ gibt es nicht.", new.user));
    }
    std::fs::write(file(&unit), new.render()).map_err(|e| format!("Dienst-Datei nicht geschrieben: {e}"))?;
    sys::run("systemctl", &["daemon-reload"])?;
    sys::run("systemctl", &[if new.autostart { "enable" } else { "disable" }, "--", &unit]).map(drop)
}

pub fn delete(who: &Who, unit: &str) -> Result<(), String> {
    spec(who, unit)?;
    sys::run("systemctl", &["disable", "--now", "--", unit])?;
    std::fs::remove_file(file(unit)).map_err(|e| e.to_string())?;
    sys::run("systemctl", &["daemon-reload"])?;
    let _ = sys::run("systemctl", &["reset-failed", "--", unit]);
    Ok(())
}
