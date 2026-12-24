//! Trägt RustRack in KI-Programme ein. Jedes hat eine eigene Datei mit MCP-Servern; ohne Eintrag dort findet es RustRack nicht.
//! Geändert wird nur auf Klick und nur der eigene Eintrag.

use crate::lang::t;
use crate::tf;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

const NAME: &str = "rustrack";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Style {
    /// `mcpServers` in einer JSON-Datei
    Json,
    /// dasselbe mit `"type": "stdio"`
    ClaudeCode,
    /// dasselbe, dazu welche Werkzeuge erlaubt sind
    Copilot,
    /// `[mcp_servers.…]` in einer TOML-Datei
    Codex,
    Grok,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State {
    Off,
    On,
    /// Eingetragen, aber mit einem anderen Pfad oder veraltet
    Stale,
    /// Die Datei ist nicht lesbar und bleibt deshalb unberührt
    Unreadable,
}

#[derive(Clone)]
pub struct Assistant {
    pub name: &'static str,
    style: Style,
    file: PathBuf,
    pub state: State,
}

struct Dirs {
    home: PathBuf,
    config: PathBuf,
    local: PathBuf,
    /// `false` beim Ausprobieren: dann zählen auch die Umgebungsvariablen der Programme nicht
    real: bool,
}

impl Dirs {
    /// `RUSTRACK_AI_HOME` nimmt einen anderen Ordner (zum Ausprobieren).
    fn get() -> Option<Dirs> {
        if let Some(h) = std::env::var_os("RUSTRACK_AI_HOME") {
            return Some(Dirs::under(h.into()));
        }
        Some(Dirs { home: dirs::home_dir()?, config: dirs::config_dir()?, local: dirs::data_local_dir()?, real: true })
    }

    fn under(home: PathBuf) -> Dirs {
        Dirs { config: home.join("AppData/Roaming"), local: home.join("AppData/Local"), home, real: false }
    }

    fn own(&self, var: &str, folder: &str) -> PathBuf {
        let set = std::env::var_os(var).filter(|v| self.real && !v.is_empty());
        set.map_or_else(|| self.home.join(folder), PathBuf::from)
    }

    /// Ordner einer App aus dem Microsoft Store
    fn package(&self, prefix: &str) -> Option<PathBuf> {
        let all = std::fs::read_dir(self.local.join("Packages")).ok()?;
        all.flatten().find(|e| e.file_name().to_string_lossy().starts_with(prefix)).map(|e| e.path())
    }
}

/// Alle bekannten Programme; ohne Datei, wenn sie auf diesem PC nicht zu finden sind.
fn known(d: &Dirs) -> Vec<(&'static str, Style, Option<PathBuf>)> {
    let within = |dir: PathBuf, file: &str| dir.is_dir().then(|| dir.join(file));
    // Die Store-Fassung liest nicht %APPDATA%, sondern ihren eigenen Ordner
    let store = d.package("Claude_").and_then(|p| within(p.join("LocalCache/Roaming/Claude"), "claude_desktop_config.json"));
    let codex = d.own("CODEX_HOME", ".codex");
    let has_codex = codex.is_dir() || d.package("OpenAI.").is_some();
    let copilot = d.own("COPILOT_HOME", ".copilot");
    let has_copilot = copilot.is_dir() || d.config.join("Code").is_dir();
    let claude = d.home.join(".claude.json");
    vec![
        ("Claude Code", Style::ClaudeCode, (claude.is_file() || d.home.join(".claude").is_dir()).then_some(claude)),
        ("Claude Desktop", Style::Json, store.or_else(|| within(d.config.join("Claude"), "claude_desktop_config.json"))),
        ("ChatGPT / Codex (OpenAI)", Style::Codex, has_codex.then(|| codex.join("config.toml"))),
        ("Grok Build (xAI)", Style::Grok, within(d.home.join(".grok"), "config.toml")),
        ("Gemini CLI (Google)", Style::Json, within(d.home.join(".gemini"), "settings.json")),
        ("GitHub Copilot / VS Code", Style::Copilot, has_copilot.then(|| copilot.join("mcp-config.json"))),
        ("Cursor", Style::Json, within(d.home.join(".cursor"), "mcp.json")),
        ("Windsurf", Style::Json, within(d.home.join(".codeium/windsurf"), "mcp_config.json")),
        ("LM Studio", Style::Json, within(d.home.join(".lmstudio"), "mcp.json")),
    ]
}

/// Gefundene Programme mit ihrem Stand und die Namen der übrigen
pub fn find() -> (Vec<Assistant>, Vec<&'static str>) {
    let Some(d) = Dirs::get() else { return (vec![], vec![]) };
    let (mut found, mut missing) = (vec![], vec![]);
    for (name, style, file) in known(&d) {
        match file {
            Some(file) => found.push(Assistant { name, style, state: state(&file, style), file }),
            None => missing.push(name),
        }
    }
    (found, missing)
}

pub fn exe() -> String {
    std::env::current_exe().map(|e| e.display().to_string()).unwrap_or_default()
}

fn entry(style: Style, exe: &str) -> Value {
    match style {
        Style::Json | Style::Grok => json!({"command": exe, "args": ["--mcp"]}),
        Style::ClaudeCode => json!({"type": "stdio", "command": exe, "args": ["--mcp"]}),
        Style::Copilot => json!({"type": "stdio", "command": exe, "args": ["--mcp"], "tools": ["*"]}),
        // Sonst wartet Codex nur 60 Sekunden, zu kurz für Rückfrage und Befehl
        Style::Codex => json!({"command": exe, "args": ["--mcp"], "tool_timeout_sec": 300}),
    }
}

/// Als Add-on liegt jede Version in einem eigenen Ordner. Was der Nutzer mit einer früheren verbunden hat, zieht hier nach.
pub fn follow_addon() {
    let (Some(dir), exe) = (crate::update::addon_dir(), exe()) else { return };
    for a in find().0.into_iter().filter(|a| a.state == State::Stale) {
        let old = read(&a.file).ok().flatten().and_then(|text| command_in(&text, a.style));
        if old.is_some_and(|old| earlier_version(&old, &exe, &dir))
            && let Err(e) = a.set(true)
        {
            eprintln!("{}: {e:#}", a.name);
        }
    }
}

/// Vor dem Entfernen als Add-on: nimmt heraus, was auf dieses Programm oder eine frühere Version davon zeigt. Server-Liste und
/// Passwörter bleiben, die gehören auch einem RustRack ohne Rusty-Files.
pub fn forget_addon() {
    let Some(dir) = crate::update::addon_dir() else { return };
    for a in find().0.into_iter().filter(|a| matches!(a.state, State::On | State::Stale)) {
        let entry = read(&a.file).ok().flatten().and_then(|text| command_in(&text, a.style));
        if entry.is_some_and(|e| within(&e, &dir)) {
            match a.set(false) {
                Ok(()) => drop(std::fs::remove_file(with_end(&dunce(&a.file), ".rustrack-sicherung"))),
                Err(e) => eprintln!("{}: {e:#}", a.name),
            }
        }
    }
}

/// Das eingetragene Programm
fn command_in(text: &str, style: Style) -> Option<String> {
    match style {
        Style::Codex | Style::Grok => Some(text.parse::<DocumentMut>().ok()?.get("mcp_servers")?.get(NAME)?.get("command")?.as_str()?.to_string()),
        _ => Some(serde_json::from_str::<Value>(text).ok()?["mcpServers"][NAME]["command"].as_str()?.to_string()),
    }
}

/// `…\rustrack\0.8.0\rustrack.exe` neben `…\rustrack\0.8.1\rustrack.exe`
fn earlier_version(old: &str, new: &str, dir: &Path) -> bool {
    old != new && within(old, dir)
}

fn within(exe: &str, dir: &Path) -> bool {
    Path::new(exe).parent().and_then(Path::parent) == Some(dir)
}

/// Eintrag für Programme, die RustRack nicht kennt
pub fn snippet() -> String {
    serde_json::to_string_pretty(&json!({"mcpServers": {NAME: entry(Style::Json, &exe())}})).unwrap_or_default()
}

fn read(file: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Ok(s) => Ok(Some(s.trim_start_matches('\u{feff}').to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn state(file: &Path, style: Style) -> State {
    match read(file) {
        Ok(None) => State::Off,
        Ok(Some(text)) => state_in(&text, style, &exe()).unwrap_or(State::Unreadable),
        Err(_) => State::Unreadable,
    }
}

fn state_in(text: &str, style: Style, exe: &str) -> Result<State> {
    // Eintragen geht genau dann, wenn auch das gelingt
    let after = changed(text, style, Some(exe))?;
    Ok(if after == text {
        State::On
    } else if changed(text, style, None)? == text {
        State::Off
    } else {
        State::Stale
    })
}

/// Der Text mit (`Some`) oder ohne (`None`) Eintrag. Alles andere bleibt, wie es war.
fn changed(text: &str, style: Style, exe: Option<&str>) -> Result<String> {
    match style {
        Style::Codex | Style::Grok => changed_toml(text, style, exe),
        _ => changed_json(text, style, exe),
    }
}

fn changed_json(text: &str, style: Style, exe: Option<&str>) -> Result<String> {
    let mut root: Value = if text.trim().is_empty() { json!({}) } else { serde_json::from_str(text)? };
    let all = root.as_object_mut().context("kein JSON-Objekt")?;
    // Claude Code kennt auch Einträge je Projekt. Sie gehen dort vor, ein veralteter würde den neuen also verdecken
    let mut projects = false;
    if style == Style::ClaudeCode {
        for p in all.get_mut("projects").and_then(Value::as_object_mut).into_iter().flat_map(|p| p.values_mut()) {
            projects |= p.get_mut("mcpServers").and_then(Value::as_object_mut).is_some_and(|servers| {
                let stale = servers.get(NAME).is_some_and(|mine| exe.is_none() || mine.get("command").and_then(Value::as_str) != exe);
                stale && servers.shift_remove(NAME).is_some()
            });
        }
    }
    match exe {
        Some(exe) => {
            let servers = all.entry("mcpServers").or_insert_with(|| json!({})).as_object_mut().context("mcpServers ist kein Objekt")?;
            let mine = servers.entry(NAME).or_insert_with(|| json!({}));
            // Was jemand selbst ergänzt hat, etwa ein Zeitlimit, bleibt
            let mine = mine.as_object_mut().context("rustrack ist kein Objekt")?;
            let Value::Object(want) = entry(style, exe) else { bail!("kein Objekt") };
            if !projects && want.iter().all(|(k, v)| mine.get(k) == Some(v)) {
                return Ok(text.to_string());
            }
            mine.extend(want);
        }
        None => {
            let gone = all.get_mut("mcpServers").and_then(Value::as_object_mut).and_then(|s| s.shift_remove(NAME));
            if gone.is_none() && !projects {
                return Ok(text.to_string());
            }
        }
    }
    Ok(serde_json::to_string_pretty(&root)? + "\n")
}

fn changed_toml(text: &str, style: Style, exe: Option<&str>) -> Result<String> {
    let mut doc: DocumentMut = text.parse()?;
    match exe {
        Some(exe) => {
            let servers = doc.entry("mcp_servers").or_insert_with(|| {
                let mut t = toml_edit::Table::new();
                t.set_implicit(true);
                t.into()
            });
            let servers = servers.as_table_like_mut().context("mcp_servers ist keine Tabelle")?;
            let mine = servers.entry(NAME).or_insert_with(toml_edit::table).as_table_like_mut().context("rustrack ist keine Tabelle")?;
            let args = |i: &toml_edit::Item| i.as_array().is_some_and(|a| a.len() == 1 && a.get(0).and_then(|v| v.as_str()) == Some("--mcp"));
            if mine.get("command").and_then(|v| v.as_str()) != Some(exe) {
                mine.insert("command", toml_edit::value(exe));
            }
            if !mine.get("args").is_some_and(args) {
                mine.insert("args", toml_edit::value(toml_edit::Array::from_iter(["--mcp"])));
            }
            if style == Style::Codex && mine.get("tool_timeout_sec").is_none() {
                mine.insert("tool_timeout_sec", toml_edit::value(300));
            }
        }
        None => {
            let gone = doc.get_mut("mcp_servers").and_then(|s| s.as_table_like_mut()).and_then(|s| s.remove(NAME));
            if gone.is_none() {
                return Ok(text.to_string());
            }
        }
    }
    Ok(doc.to_string())
}

impl Assistant {
    pub fn file(&self) -> String {
        self.file.display().to_string()
    }

    /// Trägt RustRack ein oder nimmt es heraus.
    pub fn set(&self, on: bool) -> Result<()> {
        // Erst jetzt lesen: Laufende Programme ändern ihre Datei auch selbst
        let old = read(&self.file)?;
        let exe = exe();
        ensure!(!exe.is_empty(), "eigener Pfad unbekannt");
        let new = changed(old.as_deref().unwrap_or_default(), self.style, on.then_some(exe.as_str()))
            .with_context(|| tf!("Die Datei {} ist anders aufgebaut als erwartet und bleibt unverändert", self.file()))?;
        if old.as_deref() == Some(new.as_str()) || old.is_none() && !on {
            return Ok(());
        }
        write(&self.file, &new, old.is_some()).with_context(|| tf!("{} schreiben", self.file()))
    }
}

fn with_end(file: &Path, end: &str) -> PathBuf {
    let mut p = file.as_os_str().to_owned();
    p.push(end);
    p.into()
}

/// Sichert die alte Fassung daneben und tauscht dann.
fn write(file: &Path, text: &str, exists: bool) -> Result<()> {
    // Ein Verweis soll einer bleiben
    let file = if exists { dunce(file) } else { file.to_path_buf() };
    std::fs::create_dir_all(file.parent().context(t("kein Ordner"))?)?;
    let new = with_end(&file, ".rustrack-neu");
    if exists {
        std::fs::copy(&file, with_end(&file, ".rustrack-sicherung"))?;
        // Als Kopie angelegt, damit die Zugriffsrechte dieselben sind
        std::fs::copy(&file, &new)?;
    }
    std::fs::write(&new, text)?;
    std::fs::rename(&new, &file).inspect_err(|_| {
        let _ = std::fs::remove_file(&new);
    })?;
    Ok(())
}

fn dunce(file: &Path) -> PathBuf {
    std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_version_of_the_add_on_is_followed() {
        let dir = Path::new(r"C:\a\rustyfiles-addons\rustrack");
        let new = r"C:\a\rustyfiles-addons\rustrack\0.8.1\rustrack.exe";
        assert!(earlier_version(r"C:\a\rustyfiles-addons\rustrack\0.8.0\rustrack.exe", new, dir));
        assert!(!earlier_version(new, new, dir));
        assert!(!earlier_version(r"D:\RustRack.exe", new, dir));
        for style in ALL {
            assert_eq!(command_in(&changed("", style, Some(EXE)).unwrap(), style).as_deref(), Some(EXE), "{style:?}");
        }
    }

    const EXE: &str = r"C:\Pro gramme\RustRack.exe";
    const ALL: [Style; 5] = [Style::Json, Style::ClaudeCode, Style::Copilot, Style::Codex, Style::Grok];

    #[test]
    fn an_entry_comes_and_goes_and_leaves_the_rest() {
        for style in ALL {
            let toml = matches!(style, Style::Codex | Style::Grok);
            let old = if toml {
                "# meine Notiz\nmodel = \"x\" # hier auch\n\n[mcp_servers.andere]\ncommand = \"a\"\n\n[z]\nb = 1\n"
            } else {
                "{\n  \"z\": 1.10,\n  \"kosten\": 0.30000000000000004,\n  \"mcpServers\": {\n    \"andere\": {\n      \"command\": \"a\"\n    }\n  },\n  \"a\": \"ü\"\n}\n"
            };
            assert_eq!(state_in(old, style, EXE).unwrap(), State::Off);
            let on = changed(old, style, Some(EXE)).unwrap();
            assert_eq!(state_in(&on, style, EXE).unwrap(), State::On);
            assert_eq!(state_in(&on, style, r"D:\neu.exe").unwrap(), State::Stale);
            assert_eq!(changed(&on, style, Some(EXE)).unwrap(), on, "zweimal ist wie einmal");
            let command = if toml {
                on.parse::<DocumentMut>().unwrap()["mcp_servers"]["rustrack"]["command"].as_str().map(String::from)
            } else {
                serde_json::from_str::<Value>(&on).unwrap()["mcpServers"]["rustrack"]["command"].as_str().map(String::from)
            };
            assert_eq!(command.as_deref(), Some(EXE));
            let off = changed(&on, style, None).unwrap();
            assert_eq!(off.replace("1.10", "1.1"), old.replace("1.10", "1.1"), "{style:?}");
        }
    }

    #[test]
    fn stale_project_entries_do_not_hide_the_new_one() {
        let old = r#"{"mcpServers":{"rustrack":{"type":"stdio","command":"neu","args":["--mcp"]}},
            "projects":{"p":{"mcpServers":{"rustrack":{"command":"weg"},"andere":{"command":"x"}}},"q":{}}}"#;
        assert_eq!(state_in(old, Style::ClaudeCode, "neu").unwrap(), State::Stale);
        let on = changed(old, Style::ClaudeCode, Some("neu")).unwrap();
        assert_eq!(state_in(&on, Style::ClaudeCode, "neu").unwrap(), State::On);
        let v: Value = serde_json::from_str(&on).unwrap();
        assert_eq!(v["projects"]["p"]["mcpServers"], json!({"andere": {"command": "x"}}));
        assert_eq!(v["mcpServers"]["rustrack"]["command"], "neu");
    }

    #[test]
    fn new_files_and_own_additions() {
        for style in ALL {
            let on = changed("", style, Some(EXE)).unwrap();
            assert_eq!(state_in(&on, style, EXE).unwrap(), State::On, "{on}");
        }
        let own = "[mcp_servers.rustrack]\ncommand = \"alt\"\ntool_timeout_sec = 900\n";
        assert!(changed(own, Style::Codex, Some(EXE)).unwrap().contains("tool_timeout_sec = 900"));
    }

    #[test]
    fn strange_files_stay_untouched() {
        let dir = std::env::temp_dir().join(format!("rustrack-ki-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".gemini")).unwrap();
        std::fs::create_dir_all(dir.join("AppData/Local/Packages/Claude_x/LocalCache/Roaming/Claude")).unwrap();
        let file = dir.join(".gemini/settings.json");
        let odd = "{ // Kommentar\n \"mcpServers\": {} }";
        std::fs::write(&file, odd).unwrap();
        let a = Assistant { name: "", style: Style::Json, state: state(&file, Style::Json), file: file.clone() };
        assert!(a.state == State::Unreadable && a.set(true).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), odd);
        for bad in ["[]", "{\"mcpServers\": []}", "kaputt"] {
            assert!(changed(bad, Style::Json, Some(EXE)).is_err());
        }
        // Gefunden wird nur, was da ist; die Store-Fassung von Claude in ihrem eigenen Ordner
        let found: Vec<_> = known(&Dirs::under(dir.clone())).into_iter().filter_map(|(n, _, f)| Some((n, f?))).collect();
        assert_eq!(found.iter().map(|f| f.0).collect::<Vec<_>>(), ["Claude Desktop", "Gemini CLI (Google)"]);
        assert!(found[0].1.starts_with(dir.join("AppData/Local/Packages")));
        let claude = Assistant { name: "", style: Style::Json, state: State::Off, file: found[0].1.clone() };
        claude.set(true).unwrap();
        assert_eq!(state(&claude.file, Style::Json), State::On);
        claude.set(false).unwrap();
        assert_eq!(state(&claude.file, Style::Json), State::Off);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
