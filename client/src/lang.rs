//! Sprache der Oberfläche. Der deutsche Text ist der Schlüssel, das Englische steht in `lang_en.rs`.
//!
//! `t("Öffnen")` übersetzt einen festen Text, `tf!("{} Einträge", n)` einen mit Werten. `tr` ist für fertige Meldungen, etwa vom
//! Agent: Er spricht immer Deutsch, damit auch ältere Agents verstanden werden.

use crate::lang_en::EN;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lang {
    /// wie Windows: Deutsch auf deutschem Windows, sonst Englisch
    #[default]
    System,
    German,
    English,
}

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn set(l: Lang) {
    let english = match l {
        Lang::German => false,
        Lang::English => true,
        Lang::System => !system_german(),
    };
    ENGLISH.store(english, Ordering::Relaxed);
    gpui_kit::component::set_locale("en");
}

pub fn english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

#[cfg(windows)]
fn system_german() -> bool {
    // Die unteren zehn Bit sind die Sprache ohne das Land; 7 = Deutsch
    unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() & 0x3FF == 7 }
}

#[cfg(not(windows))]
fn system_german() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).is_some_and(|v| v.starts_with("de"))
}

static EXACT: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| EN.iter().copied().collect());

/// Vorlagen mit Lücken; die mit dem meisten festen Text zuerst, damit die genaueste gewinnt.
static PATTERNS: LazyLock<Vec<(Vec<&str>, &str)>> = LazyLock::new(|| {
    let mut v: Vec<(Vec<&str>, &str)> = EN.iter().filter(|(de, _)| de.contains("{}")).map(|(de, en)| (de.split("{}").collect(), *en)).collect();
    v.sort_by_key(|(parts, _)| std::cmp::Reverse(parts.iter().map(|p| p.len()).sum::<usize>()));
    v
});

/// Ein fester Text in der gewählten Sprache
pub fn t(german: &'static str) -> &'static str {
    if english() { EXACT.get(german).copied().unwrap_or(german) } else { german }
}

/// Setzt Werte in `{}` ein; `{0}`, `{1}` … dürfen im Englischen eine andere Reihenfolge haben.
fn insert(pattern: &str, args: &[String]) -> String {
    let (mut out, mut rest, mut next) = (String::new(), pattern, 0);
    while let Some(i) = rest.find('{') {
        let Some(end) = rest[i..].find('}').map(|e| i + e) else { break };
        out += &rest[..i];
        let n = rest[i + 1..end].parse().unwrap_or(next);
        next = n + 1;
        out += args.get(n).map_or("", String::as_str);
        rest = &rest[end + 1..];
    }
    out + rest
}

/// Hinter `tf!`
pub fn fill(german: &'static str, args: &[String]) -> String {
    insert(t(german), args)
}

/// Text mit Werten: `tf!("{} von {}", a, b)`. Die Werte selbst werden nie übersetzt.
#[macro_export]
macro_rules! tf {
    ($key:literal $(, $arg:expr)* $(,)?) => { $crate::lang::fill($key, &[$($arg.to_string()),*]) };
}

/// Die Stücke, die in den Lücken von `parts` stehen
fn holes(parts: &[&str], s: &str) -> Option<Vec<String>> {
    let (first, last) = (parts.first()?, parts.last()?);
    let mut rest = s.strip_prefix(first)?;
    let mut out = Vec::new();
    for p in &parts[1..parts.len() - 1] {
        let i = rest.find(p)?;
        out.push(rest[..i].to_string());
        rest = &rest[i + p.len()..];
    }
    out.push(rest.strip_suffix(last)?.to_string());
    Some(out)
}

fn known(s: &str) -> Option<String> {
    if let Some(en) = EXACT.get(s) {
        return Some(en.to_string());
    }
    PATTERNS.iter().find_map(|(parts, en)| Some(insert(en, &holes(parts, s)?)))
}

/// Eine fertige Meldung. Aneinandergehängte Fehler („Datei lesen: Zugriff verweigert“) werden Stück für Stück übersetzt.
pub fn tr(s: &str) -> String {
    if !english() {
        return s.to_string();
    }
    if let Some(en) = known(s) {
        return en;
    }
    match s.split_once(": ") {
        Some((head, tail)) => format!("{}: {}", known(head).unwrap_or_else(|| head.to_string()), tr(tail)),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(s: &str) -> usize {
        s.matches('{').count()
    }

    #[test]
    fn table_is_complete_and_consistent() {
        let mut seen = std::collections::HashSet::new();
        for (de, en) in EN {
            assert!(seen.insert(de), "doppelt: {de}");
            assert!(!en.is_empty() && count(de) == count(en), "Lücken passen nicht: {de}");
        }
        // Jeder Text, den der Quellcode übersetzen lässt, hat eine Übersetzung (oder ist in beiden Sprachen gleich)
        let same = ["RustRack", "Name", "Status", "Autostart", "Port"];
        let mut missing = Vec::new();
        for f in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap() {
            let path = f.unwrap().path();
            if path.ends_with("lang.rs") {
                continue;
            }
            let code = std::fs::read_to_string(&path).unwrap();
            let code = code.split("mod tests {").next().unwrap();
            for start in ["t(\"", "tf!(\""] {
                for (i, _) in code.match_indices(start) {
                    if start == "t(\"" && code[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '.') {
                        continue;
                    }
                    let text = &code[i + start.len()..];
                    let text = text[..text.find('"').unwrap()].replace("\\n", "\n");
                    if !seen.contains(&text.as_str()) && !same.contains(&text.as_str()) {
                        missing.push(format!("{}: {text}", path.file_name().unwrap().to_string_lossy()));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "ohne Übersetzung:\n{}", missing.join("\n"));
    }

    #[test]
    fn finished_messages() {
        let parts = |de: &'static str| de.split("{}").collect::<Vec<_>>();
        assert_eq!(holes(&parts("„{}“ mit {} Prozessen"), "„a“ b“ mit 3 Prozessen"), Some(vec!["a“ b".into(), "3".into()]));
        assert_eq!(holes(&parts("Dienst {}"), "Konto x"), None);
        assert_eq!(insert("{1} of {0}", &["a".into(), "b".into()]), "b of a");
        // Werte bleiben, wie sie sind, auch mit geschweiften Klammern
        assert_eq!(insert("Delete {}?", &["{0}{}".into()]), "Delete {0}{}?");
        assert_eq!(known("Den Linux-User „Löschen“ gibt es nicht.").unwrap(), "The Linux user “Löschen” does not exist.");
        assert_eq!(known("Das kennt niemand"), None);
        assert_eq!(known("Dienst x.service neu starten").unwrap(), "Restart service x.service");
        assert_eq!(known("Prozess sleep (12) beenden (sofort)").unwrap(), "End process sleep (12) (force)");
        assert_eq!(known("Dienst x speichern (User max): ./start.sh").unwrap(), "Save service x (user max): ./start.sh");
    }
}
