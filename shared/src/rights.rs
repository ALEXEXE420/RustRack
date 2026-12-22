//! Accounts, Rollen und Einzelrechte. Der Agent entscheidet damit; der Client blendet damit nur aus.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    Operator,
    #[default]
    Viewer,
    Custom,
}

impl Role {
    pub const ALL: [Role; 4] = [Role::Admin, Role::Operator, Role::Viewer, Role::Custom];

    pub fn label(self) -> &'static str {
        match self {
            Role::Admin => "Admin",
            Role::Operator => "Operator",
            Role::Viewer => "Betrachter",
            Role::Custom => "Eigene Rolle",
        }
    }
}

/// Für welche Dienste ein Recht gilt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    #[default]
    None,
    Only(Vec<String>),
    All,
}

impl Scope {
    /// `unit` mit oder ohne „.service“
    pub fn allows(&self, unit: &str) -> bool {
        let bare = |s: &str| s.trim_end_matches(".service").to_string();
        match self {
            Scope::None => false,
            Scope::All => true,
            Scope::Only(v) => v.iter().any(|s| bare(s) == bare(unit)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Screen {
    #[default]
    None,
    View,
    Control,
}

/// Ordner, für den der Agent dem Linux-User Rechte setzt (ACL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub path: String,
    /// Schreiben schließt unter Linux das Löschen ein
    pub write: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SudoRule {
    /// alle ausführbaren Dateien im Ordner
    All,
    Files(Vec<String>),
    /// Dateiendungen ohne Punkt
    Extensions(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SudoFolder {
    pub path: String,
    pub rule: SudoRule,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rights {
    /// Prozesse beenden (root-Prozesse nur mit `accounts`)
    pub kill: bool,
    /// Dienste starten, stoppen, neu starten
    pub services: Scope,
    /// Befehle in die Konsolen dieser Dienste eingeben (bei Diensten von root nur als root)
    pub commands: bool,
    /// Autostart anlegen und ändern
    pub autostart: bool,
    pub console: bool,
    pub files: bool,
    pub folders: Vec<Folder>,
    pub sudo: Vec<SudoFolder>,
    pub screen: Screen,
    /// Verwaltung. Wer Rechte vergeben darf, kann sich selbst alles geben: Das ist der Admin.
    pub accounts: bool,
}

impl Rights {
    pub fn admin() -> Rights {
        Rights {
            kill: true,
            services: Scope::All,
            commands: true,
            autostart: true,
            console: true,
            files: true,
            screen: Screen::Control,
            accounts: true,
            ..Default::default()
        }
    }

    /// Was eine Rolle wirklich darf. Ordner und sudo-Freigaben vergibt der Admin immer einzeln, sie gelten bei jeder Rolle.
    pub fn of(role: Role, own: &Rights) -> Rights {
        let base = match role {
            Role::Admin => Rights::admin(),
            Role::Operator => {
                Rights { kill: true, services: Scope::All, commands: true, autostart: true, console: true, files: true, ..Default::default() }
            }
            Role::Viewer => Rights::default(),
            Role::Custom => Rights { accounts: false, ..own.clone() },
        };
        Rights { folders: own.folders.clone(), sudo: own.sudo.clone(), ..base }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Name des Linux-Users
    pub name: String,
    pub role: Role,
    #[serde(default)]
    pub rights: Rights,
    #[serde(default)]
    pub locked: bool,
}

impl Account {
    pub fn effective(&self) -> Rights {
        if self.locked { Rights::default() } else { Rights::of(self.role, &self.rights) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_decide_and_own_rights_only_count_for_the_own_role() {
        let greedy = Rights { accounts: true, kill: true, console: true, ..Default::default() };
        assert_eq!(Rights::of(Role::Viewer, &greedy), Rights::default());
        assert!(!Rights::of(Role::Operator, &greedy).accounts);
        let custom = Rights::of(Role::Custom, &greedy);
        assert!(custom.kill && !custom.accounts, "Verwaltung gibt es nur als Admin");
        assert!(Rights::of(Role::Admin, &Rights::default()).accounts);
        let locked = Account { role: Role::Admin, locked: true, ..Default::default() };
        assert_eq!(locked.effective(), Rights::default());
    }

    #[test]
    fn scope_matches_the_whole_name() {
        let s = Scope::Only(vec!["mc".into()]);
        assert!(s.allows("mc.service") && s.allows("mc"));
        assert!(!s.allows("mc2.service") && !s.allows("ssh.service"));
    }
}
