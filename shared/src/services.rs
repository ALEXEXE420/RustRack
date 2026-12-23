//! systemd-Dienste: Liste lesen, eigene Dienste schreiben. Mit und ohne Agent dieselbe Auswertung.

use crate::AGENT_PATH;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Nur Dienste mit diesem Anfang hat RustRack angelegt; nur sie lassen sich hier ändern und löschen.
pub const PREFIX: &str = "rustrack-app-";

pub const SHOW: &str = "systemctl show --type=service --no-pager -p Id,Description,ActiveState,SubState,UnitFileState,MainPID,MemoryCurrent '*'";
pub const FILES: &str = "systemctl list-unit-files --type=service --no-legend --no-pager --plain";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Service {
    /// vollständiger Name mit „.service“
    pub unit: String,
    pub description: String,
    pub active: String,
    pub sub: String,
    /// enabled, disabled, static, masked …
    pub file_state: String,
    pub pid: u32,
    pub mem_bytes: u64,
}

impl Service {
    pub fn running(&self) -> bool {
        matches!(self.active.as_str(), "active" | "activating" | "reloading")
    }
    pub fn enabled(&self) -> bool {
        self.file_state.starts_with("enabled")
    }
    /// „static“ und Ähnliches kennt kein An und Aus.
    pub fn can_toggle(&self) -> bool {
        matches!(self.file_state.as_str(), "enabled" | "disabled" | "enabled-runtime")
    }
    pub fn own(&self) -> bool {
        self.unit.starts_with(PREFIX)
    }
    pub fn label(&self) -> &str {
        let n = self.unit.trim_end_matches(".service");
        n.strip_prefix(PREFIX).unwrap_or(n)
    }
}

pub fn parse(show: &str, files: &str) -> Vec<Service> {
    let mut all: BTreeMap<String, Service> = BTreeMap::new();
    for block in show.split("\n\n") {
        let mut s = Service::default();
        for l in block.lines() {
            let Some((k, v)) = l.split_once('=') else { continue };
            match k {
                "Id" => s.unit = v.into(),
                "Description" => s.description = v.into(),
                "ActiveState" => s.active = v.into(),
                "SubState" => s.sub = v.into(),
                "UnitFileState" => s.file_state = v.into(),
                "MainPID" => s.pid = v.parse().unwrap_or(0),
                // ohne Messung meldet systemd „[not set]“ oder die größte Zahl
                "MemoryCurrent" => s.mem_bytes = v.parse().ok().filter(|n| *n < u64::MAX / 2).unwrap_or(0),
                _ => {}
            }
        }
        if s.unit.ends_with(".service") {
            all.insert(s.unit.clone(), s);
        }
    }
    for l in files.lines() {
        let mut f = l.split_whitespace();
        let (Some(unit), Some(state)) = (f.next(), f.next()) else { continue };
        // Vorlagen („name@.service“) sind selbst keine Dienste
        if unit.ends_with(".service") && !unit.ends_with("@.service") {
            all.entry(unit.into()).or_insert_with(|| Service {
                unit: unit.into(),
                active: "inactive".into(),
                sub: "dead".into(),
                file_state: state.into(),
                ..Default::default()
            });
        }
    }
    all.into_values().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Start,
    Stop,
    Restart,
    Enable,
    Disable,
}

impl Action {
    pub fn verb(self) -> &'static str {
        match self {
            Action::Start => "start",
            Action::Stop => "stop",
            Action::Restart => "restart",
            Action::Enable => "enable",
            Action::Disable => "disable",
        }
    }
    /// Fürs Protokoll
    pub fn label(self) -> &'static str {
        match self {
            Action::Start => "starten",
            Action::Stop => "stoppen",
            Action::Restart => "neu starten",
            Action::Enable => "in den Autostart aufnehmen",
            Action::Disable => "aus dem Autostart nehmen",
        }
    }
    pub fn autostart(self) -> bool {
        matches!(self, Action::Enable | Action::Disable)
    }
}

/// Ein von RustRack angelegter Dienst, z. B. ein Spieleserver.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    /// kurzer Name ohne Vorsatz
    pub name: String,
    pub description: String,
    /// Befehl, wie man ihn in der Konsole eingeben würde
    pub command: String,
    pub folder: String,
    pub user: String,
    /// nach einem Absturz neu starten
    pub restart: bool,
    /// beim Hochfahren starten
    pub autostart: bool,
}

/// Name eines Dienstes, der gefahrlos in Befehlen stehen darf.
pub fn valid_unit(unit: &str) -> bool {
    unit.len() <= 200
        && unit.strip_suffix(".service").is_some_and(|n| !n.is_empty())
        && !unit.starts_with(['-', '.'])
        && unit.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.@:\\".contains(&b))
}

pub fn valid_user(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Absoluter, schon aufgeräumter Pfad ohne Steuerzeichen.
pub fn valid_path(p: &str) -> bool {
    p.starts_with('/')
        && p.len() < 4096
        && !p.contains(char::is_control)
        && (p == "/" || p[1..].split('/').all(|c| !c.is_empty() && c != "." && c != ".."))
}

impl Spec {
    pub fn unit(&self) -> String {
        format!("{PREFIX}{}.service", self.name)
    }

    pub fn check(&self) -> Result<(), String> {
        let name_ok = (1..=40).contains(&self.name.len())
            && self.name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && self.name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !name_ok {
            return Err("Der Name darf nur aus Buchstaben, Ziffern, - und _ bestehen (höchstens 40 Zeichen).".into());
        }
        // Ein Zeilenumbruch könnte eigene Zeilen in die Dienst-Datei schmuggeln, etwa „User=root“
        if [&self.description, &self.command, &self.folder].iter().any(|s| s.contains(char::is_control)) {
            return Err("Zeilenumbrüche und Steuerzeichen sind nicht erlaubt.".into());
        }
        if self.command.trim().is_empty() {
            return Err("Bitte einen Befehl eingeben.".into());
        }
        if !self.folder.is_empty() && !valid_path(&self.folder) {
            return Err("Der Ordner muss ein vollständiger Pfad sein, z. B. /home/steam/server.".into());
        }
        if !valid_user(&self.user) {
            return Err("Der Linux-User ist ungültig.".into());
        }
        Ok(())
    }

    /// Inhalt der Dienst-Datei. Die erste Zeile trägt die Angaben für das spätere Bearbeiten.
    pub fn render(&self) -> String {
        // `rustrack-agent console` gibt dem Befehl ein Terminal, damit man später in seine Konsole tippen kann.
        // Der Befehl läuft in einer Shell: So kann er nicht mit einem der Sonderzeichen beginnen, mit denen systemd
        // Befehle als root startet („+“, „!“), und verhält sich wie in der Konsole.
        let command = self.command.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$");
        let mut s = format!(
            "# RustRack {}\n[Unit]\nDescription={}\nAfter=network-online.target\nWants=network-online.target\nStartLimitIntervalSec=300\nStartLimitBurst=10\n\n\
             [Service]\nUser={}\nExecStart={AGENT_PATH} console \"{command}\"\nRuntimeDirectory={PREFIX}{}\nRuntimeDirectoryMode=0700\n",
            serde_json::to_string(self).unwrap_or_default(),
            if self.description.is_empty() { &self.name } else { &self.description }.replace('%', "%%"),
            self.user,
            self.name,
        );
        if !self.folder.is_empty() {
            s += &format!("WorkingDirectory={}\n", self.folder.replace('%', "%%"));
        }
        if self.restart {
            s += "Restart=on-failure\nRestartSec=5\n";
        }
        s + "\n[Install]\nWantedBy=multi-user.target\n"
    }

    pub fn from_unit(text: &str) -> Option<Spec> {
        serde_json::from_str(text.lines().next()?.strip_prefix("# RustRack ")?).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_and_unloaded_services_are_merged() {
        let show = "Id=ssh.service\nDescription=SSH = gut\nActiveState=active\nSubState=running\nUnitFileState=enabled\nMainPID=9\nMemoryCurrent=2048\n\n\
                    Id=x.service\nActiveState=failed\nMemoryCurrent=18446744073709551615\n";
        let v = parse(show, "ssh.service enabled enabled\ncron.service disabled enabled\ngetty@.service enabled enabled\n");
        assert_eq!(v.iter().map(|s| s.unit.as_str()).collect::<Vec<_>>(), ["cron.service", "ssh.service", "x.service"]);
        assert_eq!((v[1].description.as_str(), v[1].pid, v[1].mem_bytes, v[2].mem_bytes), ("SSH = gut", 9, 2048, 0));
        assert!(v[0].can_toggle() && !v[0].enabled() && v[1].running());
    }

    fn spec() -> Spec {
        Spec { name: "mc".into(), command: "java -jar \"a b.jar\" $X 100%".into(), folder: "/srv/mc".into(), user: "steam".into(), restart: true, ..Default::default() }
    }

    #[test]
    fn a_spec_survives_its_unit_file() {
        let s = spec();
        assert_eq!(s.check(), Ok(()));
        let text = s.render();
        assert_eq!(Spec::from_unit(&text), Some(s));
        assert!(text.contains("ExecStart=/usr/local/bin/rustrack-agent console \"java -jar \\\"a b.jar\\\" $$X 100%%\"\n"), "{text}");
    }

    #[test]
    fn nothing_can_be_smuggled_into_the_unit() {
        for bad in [
            Spec { command: "x\nUser=root".into(), ..spec() },
            Spec { description: "x\n[Service]".into(), ..spec() },
            Spec { folder: "/a/../etc".into(), ..spec() },
            Spec { user: "root\nX=1".into(), ..spec() },
            Spec { name: "../x".into(), ..spec() },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
        assert!(Spec { command: "+/bin/id".into(), ..spec() }.render().contains("ExecStart=/usr/local/bin/rustrack-agent console \"+/bin/id\""));
        assert!(valid_unit("getty@tty1.service") && !valid_unit("--x.service") && !valid_unit("a;b.service") && !valid_unit("a.timer"));
    }
}
