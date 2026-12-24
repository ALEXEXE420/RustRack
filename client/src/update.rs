//! Updates über GitHub Releases. Eingespielt wird nur, was mit dem geheimen Schlüssel des Herausgebers unterschrieben ist: Wer das
//! Repo oder den Download manipuliert, kommt damit nicht durch. Die Unterschrift gilt für genau eine Version und Plattform.

use anyhow::{Context, Result, bail, ensure};
use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, UnparsedPublicKey};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Zwei Zeilen: „repo=besitzer/name“ und „key=…“ (öffentlicher Schlüssel, hex). Legt tools/release.ps1 an.
const CONFIG: &str = include_str!("../update.conf");
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Damit startet sich das Programm nach einem Update neu.
pub const RESTART: &str = "--nach-update";
const MAX: u64 = 300 * 1024 * 1024;

pub fn setting(name: &str) -> Option<&'static str> {
    CONFIG.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v.trim()).filter(|v| !v.is_empty())
}

/// Liegt dieses Programm im Add-on-Ordner von Rusty-Files (`…\rustrack\<Version>\rustrack.exe`)? Dann gehört es dem Add-on-Store:
/// `installed.json` nennt die Version, ein eigenes Update würde ihr widersprechen.
pub fn addon_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?;
    (dir.file_name()? == "rustrack" && dir.join("installed.json").is_file()).then(|| dir.to_path_buf())
}

pub fn configured() -> bool {
    setting("repo").is_some() && setting("key").is_some() && addon_dir().is_none()
}

pub fn asset() -> String {
    format!("RustRack-{}-{}{}", std::env::consts::OS, std::env::consts::ARCH, std::env::consts::EXE_SUFFIX)
}

/// „v1.2.3“ oder „1.2.3“
pub fn parse(v: &str) -> Option<[u32; 3]> {
    let mut p = v.trim().trim_start_matches('v').split('.').map(|n| n.parse().ok());
    let r = [p.next()??, p.next()??, p.next()??];
    p.next().is_none().then_some(r)
}

pub fn newer(a: &str, than: &str) -> bool {
    matches!((parse(a), parse(than)), (Some(a), Some(b)) if a > b)
}

/// Was unterschrieben wird
pub fn message(version: &str, asset: &str, data: &[u8]) -> Vec<u8> {
    let mut m = format!("RustRack {version} {asset}\n").into_bytes();
    m.extend_from_slice(digest(&SHA256, data).as_ref());
    m
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (s.len().is_multiple_of(2) && s.is_ascii()).then(|| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect())?
}

pub fn verify(key: &str, version: &str, asset: &str, data: &[u8], sig: &[u8]) -> Result<()> {
    let key = unhex(key).context("ungültiger öffentlicher Schlüssel")?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&message(version, asset, data), sig)
        .map_err(|_| anyhow::anyhow!("Die Unterschrift des Updates stimmt nicht. Es wurde nichts geändert."))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
}

fn get(url: &str, max: u64) -> Result<Vec<u8>> {
    let agent: ureq::Agent = ureq::Agent::config_builder().https_only(true).timeout_global(Some(Duration::from_secs(600))).build().into();
    let mut r = agent.get(url).header("User-Agent", "RustRack").header("Accept", "application/vnd.github+json, */*").call()?;
    Ok(r.body_mut().with_config().limit(max).read_to_vec()?)
}

/// Neueste Version, falls sie neuer ist als diese. Blockiert, also nicht im Oberflächen-Thread aufrufen.
pub fn check() -> Result<Option<Release>> {
    let repo = setting("repo").context("Für Updates ist noch kein GitHub-Repo eingetragen.")?;
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let json: serde_json::Value = match get(&url, 4 * 1024 * 1024) {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(e) if matches!(e.downcast_ref(), Some(ureq::Error::StatusCode(404))) => return Ok(None), // noch kein Release
        Err(e) => return Err(e.context("GitHub nicht erreichbar")),
    };
    let version = json["tag_name"].as_str().unwrap_or_default().trim_start_matches('v').to_string();
    if !newer(&version, VERSION) {
        return Ok(None);
    }
    Ok(Some(Release { url: format!("https://github.com/{repo}/releases/download/v{version}/{}", asset()), version }))
}

/// Lädt, prüft und tauscht das Programm. Danach muss es neu starten.
pub fn install(r: &Release) -> Result<PathBuf> {
    let key = setting("key").context("Für Updates ist noch kein Schlüssel eingetragen.")?;
    let sig = get(&format!("{}.sig", r.url), 1024).context("Unterschrift laden")?;
    let data = get(&r.url, MAX).context("Update laden")?;
    verify(key, &r.version, &asset(), &data, &sig)?;
    let exe = std::env::current_exe()?;
    replace(&exe, &data)?;
    Ok(exe)
}

fn sibling(exe: &Path, end: &str) -> PathBuf {
    let mut p = exe.as_os_str().to_owned();
    p.push(end);
    p.into()
}

/// Ein laufendes Programm lässt sich unter Windows nicht überschreiben, aber umbenennen.
fn replace(exe: &Path, data: &[u8]) -> Result<()> {
    let (new, old) = (sibling(exe, ".neu"), sibling(exe, ".alt"));
    std::fs::write(&new, data).with_context(|| format!("{} schreiben", new.display()))?;
    #[cfg(unix)]
    std::fs::set_permissions(&new, std::fs::metadata(exe)?.permissions())?;
    let _ = std::fs::remove_file(&old);
    // Ein KI-Assistent kann die vorige Fassung noch benutzen (`--mcp`), dann ist sie gesperrt
    let old = if old.exists() { sibling(exe, &format!(".{}.alt", std::process::id())) } else { old };
    std::fs::rename(exe, &old).context("altes Programm beiseite legen")?;
    if let Err(e) = std::fs::rename(&new, exe) {
        std::fs::rename(&old, exe).context("altes Programm zurückholen")?;
        bail!("Das neue Programm ließ sich nicht einsetzen: {e}");
    }
    ensure!(std::fs::metadata(exe)?.len() == data.len() as u64, "Das Update wurde nicht vollständig geschrieben.");
    Ok(())
}

/// Räumt nach einem Update die alte Fassung weg.
pub fn clean_up() {
    if let Ok(exe) = std::env::current_exe() {
        let mine = exe.file_name().map(|n| format!("{}.", n.to_string_lossy())).unwrap_or_default();
        for f in exe.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            // „RustRack.exe.alt“ oder „RustRack.exe.123.alt“
            if name.strip_prefix(&mine).and_then(|r| r.strip_suffix("alt")).is_some_and(|r| r.bytes().all(|b| b.is_ascii_digit() || b == b'.')) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn versions_compare_as_numbers() {
        assert!(newer("v0.10.0", "0.9.9") && !newer("0.1.0", "0.1.0") && !newer("kaputt", "0.1.0") && !newer("0.2.0-beta", "0.1.0"));
    }

    #[test]
    fn only_the_exact_signed_file_passes() {
        let pair = Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap().as_ref()).unwrap();
        let key: String = pair.public_key().as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let sig = pair.sign(&message("1.2.3", "X", b"programm"));
        let ok = |v, a, d: &[u8]| verify(&key, v, a, d, sig.as_ref()).is_ok();
        assert!(ok("1.2.3", "X", b"programm"));
        assert!(!ok("1.2.3", "X", b"programm!") && !ok("1.2.4", "X", b"programm") && !ok("1.2.3", "Y", b"programm"));
        assert!(verify("", "1.2.3", "X", b"programm", sig.as_ref()).is_err());
    }

    #[test]
    fn replacing_keeps_the_old_file_aside() {
        let dir = std::env::temp_dir().join(format!("rustrack-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("p.exe");
        std::fs::write(&exe, "alt").unwrap();
        replace(&exe, b"neu!").unwrap();
        assert_eq!((std::fs::read(&exe).unwrap(), std::fs::read(dir.join("p.exe.alt")).unwrap()), (b"neu!".to_vec(), b"alt".to_vec()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
