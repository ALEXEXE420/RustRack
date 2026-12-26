//! Gespeicherte Server und bekannte Host-Schlüssel (JSON im Benutzerprofil). Passwörter stehen nie in der Datei, sondern im
//! Schlüsselbund des Betriebssystems.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Nachfragen, wenn der Agent fehlt
    #[default]
    Ask,
    /// Immer ohne Agent arbeiten
    Agentless,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Server {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Pfad zum privaten SSH-Schlüssel; leer = Anmeldung mit Passwort
    #[serde(default)]
    pub key_path: String,
    #[serde(default)]
    pub mode: Mode,
    /// Agent-Version beim letzten Verbinden, damit die Liste veraltete Server zeigen kann
    #[serde(default)]
    pub agent_version: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub servers: Vec<Server>,
    /// „host:port“ → Fingerabdruck, dem der Nutzer zugestimmt hat
    #[serde(default)]
    pub known_hosts: BTreeMap<String, String>,
    /// KI-Assistenten dürfen sich mit dem Fenster verbinden
    #[serde(default)]
    pub mcp: bool,
    /// Was sie ohne Nachfrage tun dürfen
    #[serde(default)]
    pub mcp_free: BTreeSet<crate::mcp::Kind>,
    /// Updates ohne Nachfrage einspielen
    #[serde(default)]
    pub auto_update: bool,
}

pub fn host_id(host: &str, port: u16) -> String {
    format!("{}:{port}", host.to_lowercase())
}

/// Ordner für Einstellungen; `RUSTRACK_CONFIG_DIR` nimmt einen anderen (zum Ausprobieren).
pub fn dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("RUSTRACK_CONFIG_DIR") {
        return Ok(d.into());
    }
    Ok(dirs::config_dir().context("kein Ordner für Einstellungen gefunden")?.join("RustRack"))
}

impl Store {
    pub fn load() -> Result<Store> {
        let path = dir()?.join("servers.json");
        match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} ist beschädigt", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
            Err(e) => Err(e).with_context(|| format!("{} lesen", path.display())),
        }
    }

    /// Schreibt neben die alte Datei und tauscht dann: Ein Absturz mittendrin kostet nicht die Server-Liste.
    pub fn save(&self) -> Result<()> {
        let dir = dir()?;
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("servers.json.neu");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, dir.join("servers.json"))?;
        Ok(())
    }
}

fn entry(id: &str) -> Result<keyring::Entry> {
    Ok(keyring::Entry::new("RustRack", id)?)
}

/// Passwort bzw. Passphrase des Schlüssels. `None`, wenn keins gespeichert ist.
pub fn secret(id: &str) -> Option<String> {
    entry(id).ok()?.get_password().ok()
}

pub fn set_secret(id: &str, secret: Option<&str>) -> Result<()> {
    match secret {
        Some(s) => entry(id)?.set_password(s)?,
        None => match entry(id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(e.into()),
        },
    }
    Ok(())
}
