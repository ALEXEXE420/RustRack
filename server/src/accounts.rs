//! Accounts und ihre Linux-User. Das Passwort ist das des Linux-Users: Es liegt nur als Hash in /etc/shadow, und SSH prüft es.

use crate::{sys, tasks};
use anyhow::{Context, Result};
use rustrack_shared::AGENT_PATH;
use rustrack_shared::protocol::AccountList;
use rustrack_shared::rights::{Account, Folder, Rights, Role, Scope, SudoRule};
use rustrack_shared::services::{valid_path, valid_user};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Mutex;

const FILE: &str = "/var/lib/rustrack/accounts.json";
static CHANGE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(flatten)]
    account: Account,
    /// Login-Shell, bevor der Agent sie durch die eingeschränkte ersetzt hat
    #[serde(default)]
    shell: Option<String>,
}

fn load() -> Result<Vec<Stored>, String> {
    match std::fs::read(FILE) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{FILE} ist beschädigt: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("{FILE}: {e}")),
    }
}

fn save(all: &[Stored]) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        let tmp = format!("{FILE}.neu");
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(all)?)?;
        f.sync_all()?;
        std::fs::rename(tmp, FILE)
    };
    write().map_err(|e| format!("Accounts nicht gespeichert: {e}"))
}

/// Wer anfragt und was er gerade darf. Wird bei jeder Aktion neu gelesen, eine Sperre wirkt also sofort.
pub struct Who {
    pub uid: u32,
    pub name: String,
    pub role: Role,
    pub rights: Rights,
}

impl Who {
    pub fn is_root(&self) -> bool {
        self.uid == 0
    }
}

pub fn identify(uid: u32) -> Option<Who> {
    let name = tasks::users().remove(&uid)?;
    let account = load().unwrap_or_else(|e| {
        eprintln!("{e}");
        vec![]
    });
    let account = account.into_iter().map(|s| s.account).find(|a| a.name == name);
    // root braucht keinen Account: Er könnte den Agent ohnehin umgehen
    if uid == 0 {
        let own = account.map(|a| a.rights).unwrap_or_default();
        return Some(Who { uid, name, role: Role::Admin, rights: Rights::of(Role::Admin, &own) });
    }
    let account = account.filter(|a| !a.locked)?;
    Some(Who { uid, role: account.role, rights: account.effective(), name })
}

pub fn init_admin(name: &str) -> Result<()> {
    if name == "root" {
        return Ok(());
    }
    anyhow::ensure!(valid_user(name), "ungültiger Name");
    let mut all = load().map_err(anyhow::Error::msg)?;
    if all.is_empty() {
        std::fs::create_dir_all(Path::new(FILE).parent().context("fester Pfad")?)?;
        all.push(Stored { account: Account { name: name.into(), role: Role::Admin, ..Default::default() }, shell: None });
        save(&all).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

/// `sudo rustrack-agent make-admin NAME`: für Server, auf denen root sich nicht über SSH anmelden darf.
pub fn make_admin(name: &str) -> Result<()> {
    anyhow::ensure!(unsafe { libc::geteuid() } == 0, "Admins ernennt nur root. Bitte mit sudo aufrufen.");
    anyhow::ensure!(passwd().iter().any(|u| u.0 == name), "Den Linux-User „{name}“ gibt es nicht.");
    let root = Who { uid: 0, name: "root".into(), role: Role::Admin, rights: Rights::admin() };
    let old = load().map_err(anyhow::Error::msg)?.into_iter().map(|s| s.account).find(|a| a.name == name);
    let account = Account { name: name.into(), role: Role::Admin, locked: false, ..old.unwrap_or_default() };
    let result = save_account(&root, account, None);
    crate::audit::log(rustrack_shared::protocol::AuditKind::Other, "root", &format!("Account {name} zum Admin machen (auf dem Server)"), result.as_ref().err().map(String::as_str));
    result.map_err(anyhow::Error::msg)?;
    println!("{name} ist jetzt Admin.");
    Ok(())
}

/// Ob dieser Linux-User sich selbst root-Rechte holen kann: root, Mitglied einer passenden Gruppe oder in sudoers genannt.
pub fn powerful(name: &str) -> bool {
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    let mut sudoers = read(Path::new("/etc/sudoers"));
    for f in std::fs::read_dir("/etc/sudoers.d").into_iter().flatten().flatten() {
        sudoers.push('\n');
        sudoers += &read(&f.path());
    }
    // Auch wer in RustRack Admin ist oder sudo-Ordner hat, besitzt Rechte, die nur root vergibt. Unlesbar zählt als ja.
    let granted = load().map_or(true, |all| all.iter().any(|s| s.account.name == name && (s.account.role == Role::Admin || !s.account.rights.sudo.is_empty())));
    granted || powerful_in(name, &read(Path::new("/etc/passwd")), &read(Path::new("/etc/group")), &sudoers)
}

fn powerful_in(name: &str, passwd: &str, group: &str, sudoers: &str) -> bool {
    const GROUPS: [&str; 10] = ["root", "sudo", "wheel", "admin", "docker", "lxd", "incus-admin", "libvirt", "disk", "shadow"];
    let user = passwd.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f[0] == name);
    let (uid, gid) = user.map_or(("", ""), |f| (f.get(2).copied().unwrap_or(""), f.get(3).copied().unwrap_or("")));
    // Alle Gruppen des Users als (Name, gid): die primäre (über die gid) und jede, in der er als Mitglied steht.
    let groups: Vec<(&str, &str)> = group
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .filter(|f| {
            let primary = !gid.is_empty() && f.get(2).is_some_and(|g| *g == gid);
            let listed = f.get(3).is_some_and(|m| m.split(',').any(|m| m == name));
            primary || listed
        })
        .map(|f| (f.first().copied().unwrap_or(""), f.get(2).copied().unwrap_or("")))
        .collect();
    let in_privileged_group = groups.iter().any(|(gname, _)| GROUPS.contains(gname));
    // sudoers-Zeile: direkt als User genannt, oder über eine Gruppe (%gruppe bzw. %#gid).
    // Mehrere stehen mit Komma getrennt; wer in einem User_Alias vorkommt, zählt vorsichtshalber immer.
    let named = sudoers.lines().flat_map(|l| {
        let l = l.trim();
        let alias = l.strip_prefix("User_Alias");
        // „a, b ALL=…“: Leerzeichen um Kommas gehören noch zur Liste
        let list = alias.unwrap_or(l).replace(", ", ",").replace(" ,", ",");
        let words = if alias.is_some() { usize::MAX } else { 1 };
        list.split_whitespace().take(words).flat_map(|w| w.split([',', '='])).map(str::to_string).collect::<Vec<_>>()
    });
    let via_sudoers = named.into_iter().any(|tok| {
        if tok == name {
            return true;
        }
        let Some(g) = tok.strip_prefix('%') else { return false };
        let g = g.strip_prefix(':').unwrap_or(g); // %:nonunix-Gruppen gleich behandeln
        match g.strip_prefix('#') {
            Some(num) => !num.is_empty() && (num == gid || groups.iter().any(|(_, ggid)| *ggid == num)),
            None => !g.is_empty() && groups.iter().any(|(gname, _)| *gname == g),
        }
    });
    uid == "0" || in_privileged_group || via_sudoers
}

/// Ein Ordner, über den man einen User übernehmen könnte: sein Home samt Schlüsseln und Startdateien
fn exposes_home(folder: &str, home: &str) -> bool {
    let hidden = Path::new(folder).strip_prefix(home).ok().and_then(|r| r.to_str()).is_some_and(|r| r.starts_with('.'));
    Path::new(home).starts_with(folder) || hidden
}

/// Root-Rechte vergibt nur root. Andere Admins verwalten die übrigen Accounts, und auch Umwege über einen Admin oder einen
/// User mit sudo sind ihnen versperrt.
fn may_grant(by: &Who, old: Option<&Account>, new: &Account, password: bool, powerful: impl Fn(&str) -> bool, homes: &[(String, String)]) -> Result<(), String> {
    if by.is_root() {
        return Ok(());
    }
    let me = by.name == new.name;
    let was_admin = old.is_some_and(|a| a.role == Role::Admin);
    if was_admin && !me {
        return Err("Admins kann nur root ändern.".into());
    }
    if new.role == Role::Admin && !was_admin {
        return Err("Zum Admin kann nur root jemanden machen.".into());
    }
    let known = |s| old.is_some_and(|a| a.rights.sudo.contains(s));
    if !new.rights.sudo.iter().all(known) {
        return Err("sudo-Rechte kann nur root vergeben.".into());
    }
    if !me && (old.is_none() || password) && powerful(&new.name) {
        return Err(format!("„{}“ hat auf diesem Server sudo- oder root-Rechte. Übernehmen oder sein Passwort ändern darf nur root.", new.name));
    }
    // Hier liegen Programme und Daten, die root ausführt oder denen Systemdienste vertrauen
    const ROOT_ONLY: [&str; 5] = ["/var/lib", "/var/cache", "/var/log", "/opt", "/snap"];
    let added = new.rights.folders.iter().filter(|f| !old.is_some_and(|a| a.rights.folders.contains(f)));
    for f in added {
        if ROOT_ONLY.iter().any(|s| overlap(&f.path, s)) {
            return Err(format!("{} darf nur root freigeben.", f.path));
        }
        if let Some((user, _)) = homes.iter().find(|(user, home)| *user != new.name && exposes_home(&f.path, home) && powerful(user)) {
            return Err(format!("{} gehört zu „{user}“, der sudo- oder root-Rechte hat. Das freigeben darf nur root.", f.path));
        }
    }
    Ok(())
}

/// (User, Home) aus /etc/passwd
fn homes() -> Vec<(String, String)> {
    std::fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some((f.first()?.to_string(), f.get(5).filter(|h| h.len() > 1)?.to_string()))
        })
        .collect()
}

/// (Name, uid, Shell) aus /etc/passwd
fn passwd() -> Vec<(String, u32, String)> {
    std::fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some((f.first()?.to_string(), f.get(2)?.parse().ok()?, f.get(6)?.to_string()))
        })
        .collect()
}

fn ordinary(uid: u32) -> bool {
    (1000..65534).contains(&uid)
}

pub fn list() -> Result<AccountList, String> {
    let accounts: Vec<Account> = load()?.into_iter().map(|s| s.account).collect();
    let free_users = passwd().into_iter().filter(|(n, uid, _)| ordinary(*uid) && accounts.iter().all(|a| a.name != *n)).map(|u| u.0).collect();
    Ok(AccountList { accounts, free_users })
}

/// Liegt `a` in `b` oder umgekehrt?
fn overlap(a: &str, b: &str) -> bool {
    Path::new(a).starts_with(b) || Path::new(b).starts_with(a)
}

fn check(a: &Account) -> Result<(), String> {
    // Schreibrechte hier wären dasselbe wie root
    const SYSTEM: [&str; 14] =
        ["/var/spool", "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/root", "/proc", "/sys", "/dev", "/run", "/var/lib/rustrack"];
    for f in &a.rights.folders {
        if !valid_path(&f.path) {
            return Err(format!("{} ist kein vollständiger Pfad.", f.path));
        }
        let p = Path::new(&f.path);
        // auch alles, was einen Systemordner enthält, also „/“ oder „/var“
        if SYSTEM.iter().any(|s| overlap(&f.path, s)) {
            return Err(format!("{} gehört zum System und lässt sich nicht freigeben.", f.path));
        }
        if std::fs::canonicalize(p).ok().as_deref() != Some(p) || !p.is_dir() {
            return Err(format!("{} ist kein vorhandener Ordner (oder eine Verknüpfung).", f.path));
        }
        if let Some(s) = a.rights.sudo.iter().find(|s| f.write && overlap(&f.path, &s.path)) {
            return Err(format!(
                "{} darf nicht zugleich beschreibbar und für sudo ({}) freigegeben sein: Das wäre voller Root-Zugriff.",
                f.path, s.path
            ));
        }
    }
    for s in &a.rights.sudo {
        if !valid_path(&s.path) {
            return Err(format!("{} ist kein vollständiger Pfad.", s.path));
        }
        if let SudoRule::Files(v) | SudoRule::Extensions(v) = &s.rule
            && (v.is_empty() || v.iter().any(|n| n.is_empty() || n.contains('/') || n.contains(char::is_control)))
        {
            return Err(format!("Die Dateien für {} sind ungültig.", s.path));
        }
    }
    if let Scope::Only(v) = &a.rights.services
        && v.iter().any(|n| n.contains(|c: char| c.is_whitespace() || c.is_control() || c == '/'))
    {
        return Err("Ein Dienstname ist ungültig.".into());
    }
    Ok(())
}

fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    Path::new(path).ancestors().skip(1).filter_map(Path::to_str).filter(|p| *p != "/")
}

/// Setzt die Ordnerrechte als ACL. Erst verschwinden alle alten, dann kommen die neuen: So bleibt nichts liegen.
fn apply_folders(user: &str, old: &[Folder], new: &[Folder]) -> Result<(), String> {
    if old.is_empty() && new.is_empty() {
        return Ok(());
    }
    if !sys::installed("setfacl") {
        sys::install(&["acl"], &["acl"], &["acl"]).map_err(|e| format!("Für Ordnerrechte fehlt das Paket „acl“: {e}"))?;
    }
    let (entry, default) = (format!("u:{user}"), format!("d:u:{user}"));
    for f in old.iter().filter(|f| Path::new(&f.path).is_dir()) {
        // -P: niemals Verknüpfungen folgen
        sys::run("setfacl", &["-R", "-P", "-x", &entry, "-x", &default, "--", &f.path])?;
        for p in ancestors(&f.path) {
            sys::run("setfacl", &["-x", &entry, "--", p])?;
        }
    }
    for f in new {
        let x = if f.write { "rwX" } else { "rX" };
        sys::run("setfacl", &["-R", "-P", "-m", &format!("{entry}:{x}"), "-m", &format!("{default}:{x}"), "--", &f.path])?;
        for p in ancestors(&f.path) {
            // nur hindurchgehen, nicht hineinsehen – und nur, wo es nicht ohnehin jeder darf
            let mode = std::fs::metadata(p).map_err(|e| format!("{p}: {e}"))?.mode();
            if mode & 0o001 == 0 && !new.iter().any(|n| Path::new(p).starts_with(&n.path)) {
                sys::run("setfacl", &["-m", &format!("{entry}:--x"), "--", p])?;
            }
        }
    }
    Ok(())
}

pub fn save_account(by: &Who, mut a: Account, password: Option<String>) -> Result<(), String> {
    let _g = CHANGE.lock().unwrap_or_else(|p| p.into_inner());
    if !valid_user(&a.name) {
        return Err("Der Name darf nur aus Kleinbuchstaben, Ziffern, - und _ bestehen (höchstens 32 Zeichen).".into());
    }
    if a.name == by.name && (a.locked || a.role != Role::Admin) {
        return Err("Du kannst dir die Verwaltung nicht selbst entziehen.".into());
    }
    if let Some(p) = &password
        && (p.chars().count() < 8 || p.contains(char::is_control))
    {
        return Err("Das Passwort braucht mindestens 8 Zeichen.".into());
    }
    a.rights.accounts = false; // kommt allein aus der Rolle
    check(&a)?;
    let mut all = load()?;
    let i = all.iter().position(|s| s.account.name == a.name);
    may_grant(by, i.map(|i| &all[i].account), &a, password.is_some(), powerful, &homes())?;
    match passwd().iter().find(|u| u.0 == a.name) {
        Some((_, uid, _)) if !ordinary(*uid) => return Err("Dieser Linux-User gehört zum System.".into()),
        Some(_) => {}
        None => {
            if password.is_none() {
                return Err("Ein neuer Account braucht ein Passwort.".into());
            }
            sys::run("useradd", &["-m", "-s", "/bin/bash", "--", &a.name])?;
        }
    }
    if let Some(p) = &password {
        sys::run_with("chpasswd", &[], &format!("{}:{p}\n", a.name))?;
    }

    let old = i.map(|i| all[i].clone()).unwrap_or_default();
    let mut stored = Stored { account: a, shell: old.shell };
    let a = &stored.account;
    let current = passwd().into_iter().find(|u| u.0 == a.name).map(|u| u.2).unwrap_or_default();
    // Ohne Konsole wird der Agent zur Login-Shell; er lässt nur die Verbindung zu sich selbst und Dateien durch.
    let console = Rights::of(a.role, &a.rights).console;
    let lost_console = !console && current != AGENT_PATH;
    if !console {
        if lost_console {
            stored.shell = Some(current);
            sys::run("usermod", &["-s", AGENT_PATH, "--", &a.name])?;
        }
    } else if current == AGENT_PATH {
        sys::run("usermod", &["-s", stored.shell.take().as_deref().unwrap_or("/bin/bash"), "--", &a.name])?;
    }
    if a.locked != old.account.locked {
        // Ein abgelaufener Account kommt auch mit SSH-Schlüssel nicht mehr herein
        sys::run("usermod", &["-e", if a.locked { "1" } else { "" }, "--", &a.name])?;
    }
    if old.account.rights.folders != a.rights.folders {
        apply_folders(&a.name, &old.account.rights.folders, &a.rights.folders)?;
    }
    let (locked, name) = (a.locked, a.name.clone());
    match i {
        Some(i) => all[i] = stored,
        None => all.push(stored),
    }
    all.sort_by(|a, b| a.account.name.cmp(&b.account.name));
    save(&all)?;
    // Eine offene SSH-Verbindung behält ihre alten Rechte: trennen
    if (locked || lost_console)
        && let Some((_, uid, _)) = passwd().into_iter().find(|u| u.0 == name)
    {
        tasks::end_processes(uid, true);
    }
    Ok(())
}

pub fn delete(by: &Who, name: &str, with_user: bool) -> Result<(), String> {
    let _g = CHANGE.lock().unwrap_or_else(|p| p.into_inner());
    if name == by.name {
        return Err("Du kannst deinen eigenen Account nicht löschen.".into());
    }
    let mut all = load()?;
    let i = all.iter().position(|s| s.account.name == name).ok_or("Diesen Account gibt es nicht.")?;
    if all[i].account.role == Role::Admin && !by.is_root() {
        return Err("Admins kann nur root löschen.".into());
    }
    let s = all.remove(i);
    let uid = passwd().into_iter().find(|u| u.0 == name).map(|u| u.1);
    if let Some(uid) = uid {
        if with_user && !ordinary(uid) {
            return Err("Dieser Linux-User gehört zum System.".into());
        }
        apply_folders(name, &s.account.rights.folders, &[])?;
        if with_user {
            tasks::end_processes(uid, false);
            sys::run("userdel", &["-r", "--", name])?;
        } else {
            if let Some(shell) = &s.shell {
                sys::run("usermod", &["-s", shell, "--", name])?;
            }
            if s.account.locked {
                sys::run("usermod", &["-e", "", "--", name])?;
            }
        }
    }
    save(&all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustrack_shared::rights::SudoFolder;

    #[test]
    fn users_with_a_way_to_root_are_found() {
        let passwd = "root:x:0:0::/root:/bin/sh\ntoor:x:0:1::/:/bin/sh\na:x:1000:1000::/home/a:\nb:x:1001:27::/home/b:\nc:x:1002:1002::/home/c:\nd:x:1003:1003::/home/d:\n";
        let group = "root:x:0:\nsudo:x:27:a\ngames:x:60:c\n";
        let who = |n| powerful_in(n, passwd, group, "# c ALL\n d ALL=(ALL) NOPASSWD: ALL\n");
        assert!(["root", "toor", "a", "b", "d"].into_iter().all(who));
        assert!(!who("c") && !who("fehlt"));
    }

    #[test]
    fn sudo_through_a_custom_group_counts_too() {
        let passwd = "e:x:1004:1004::/home/e:\nf:x:1005:1005::/home/f:\n";
        let group = "devops:x:500:e\nandere:x:501:f\n";
        // e kommt über %devops zu sudo, f über keine Zeile
        let has = |sudoers| powerful_in("e", passwd, group, sudoers);
        assert!(has("%devops ALL=(ALL) ALL\n"), "Gruppe mit Namen");
        assert!(has("%#500 ALL=(ALL) ALL\n"), "Gruppe über die gid");
        assert!(!powerful_in("f", passwd, group, "%devops ALL=(ALL) ALL\n"), "f gehört nicht dazu");
        assert!(has("x, e ALL=(ALL) ALL\n") && has("User_Alias CHEFS = x, e\n") && has("User_Alias CHEFS=%devops\n"), "Listen und Aliase");
        assert!(!has("%other ALL=(ALL) ALL\n") && !has("# %devops ALL\n"), "fremde Gruppe und Kommentar zählen nicht");
    }

    #[test]
    fn only_root_grants_root() {
        let who = |uid, name: &str| Who { uid, name: name.into(), role: Role::Admin, rights: Rights::admin() };
        let account = |name: &str, role| Account { name: name.into(), role, ..Default::default() };
        let homes = [("alex".to_string(), "/home/alex".to_string()), ("max".to_string(), "/home/max".to_string())];
        let may = |uid, old: Option<&Account>, new: &Account, password| may_grant(&who(uid, "alex"), old, new, password, |n| n == "sudoer" || n == "alex", &homes).is_ok();
        let (max, admin) = (account("max", Role::Operator), account("max", Role::Admin));
        assert!(may(1000, None, &max, true) && may(1000, Some(&max), &max, true));
        for (old, new, password) in [(None, &admin, true), (Some(&max), &admin, false), (Some(&admin), &max, false), (Some(&admin), &admin, true), (None, &account("sudoer", Role::Viewer), false)] {
            assert!(!may(1000, old, new, password) && may(0, old, new, password), "{new:?}");
        }
        let me = account("alex", Role::Admin);
        assert!(may(1000, Some(&me), &me, true), "eigenes Passwort");
        let mut sudo = max.clone();
        sudo.rights.sudo = vec![SudoFolder { path: "/opt/x".into(), rule: SudoRule::All }];
        assert!(!may(1000, Some(&max), &sudo, false) && may(0, Some(&max), &sudo, false));
        assert!(may(1000, Some(&sudo), &sudo, false) && may(1000, Some(&sudo), &max, false), "behalten und entziehen geht");
        for (path, ok) in [("/home/alex", false), ("/home", false), ("/home/alex/.ssh", false), ("/home/alex/spiel", true), ("/home/max", true), ("/srv/x", true), ("/var/lib/x", false), ("/opt/x", false)] {
            let mut f = max.clone();
            f.rights.folders = vec![Folder { path: path.into(), write: true }];
            assert_eq!(may(1000, Some(&max), &f, false), ok, "{path}");
        }
    }
}
