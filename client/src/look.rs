//! Aussehen und Sprache: was in den Einstellungen gewählt ist. Steht in einer eigenen Datei neben der Server-Liste; ein unbekannter
//! oder kaputter Wert wird zur Vorgabe, die anderen bleiben. Auswahl und Werte folgen rustyfiles (MIT, Özer Güzel).

use crate::lang::{self, Lang};
use crate::theme::Palette;
use gpui_kit::WindowBackgroundAppearance;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    System,
    Light,
    Dark,
    /// Reines Schwarz für OLED-Bildschirme: deckend, ohne Material
    Black,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Material {
    Mica,
    MicaAlt,
    Acrylic,
    Solid,
    #[default]
    Glass,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuMaterial {
    /// Glas, wenn das Fenster aus Glas ist, sonst Acryl
    #[default]
    Automatic,
    Mica,
    MicaAlt,
    Acrylic,
    Solid,
    Glass,
}

/// Regler des Glases, jeweils 0 bis 100: Unschärfe, Tönung, Brechung, Sättigung, Schleier
pub const GLASS_DEFAULT: [u8; 5] = [52, 50, 67, 62, 50];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Look {
    pub mode: Mode,
    pub material: Material,
    pub menu: MenuMaterial,
    pub glass: [u8; 5],
    pub flat_maximized: bool,
    pub freeze_behind: bool,
    pub lang: Lang,
}

const DEFAULT: Look = Look {
    mode: Mode::System,
    material: Material::Glass,
    menu: MenuMaterial::Automatic,
    glass: GLASS_DEFAULT,
    flat_maximized: false,
    freeze_behind: false,
    lang: Lang::System,
};

static LOOK: RwLock<Look> = RwLock::new(DEFAULT);
/// Das Aussehen von Rusty-Files, solange RustRack ihm folgt. In die eigene Datei kommt es nie.
static HOST: RwLock<Option<Arc<Host>>> = RwLock::new(None);
/// `look.json` von Rusty-Files und ihr Stand beim letzten Lesen
static FILE: Mutex<Option<(PathBuf, Option<Stamp>)>> = Mutex::new(None);

type Stamp = (SystemTime, u64);

/// Was `look.json` sagt (beschrieben in docs/addons.md von rustyfiles)
pub struct Host {
    look: Look,
    pub palette: Palette,
    pub font: Option<String>,
    /// Textgröße, 1 = üblich
    pub text: f32,
}

impl Host {
    fn parse(text: &[u8]) -> Option<Host> {
        let v: Value = serde_json::from_slice(text).ok()?;
        // Eine höhere Nummer heißt: Etwas bedeutet nicht mehr dasselbe
        if v["version"] != 1 {
            return None;
        }
        let mode = match v["theme"].as_str()? {
            "light" => Mode::Light,
            "black" => Mode::Black,
            _ => Mode::Dark,
        };
        let mut glass = GLASS_DEFAULT;
        for (value, name) in glass.iter_mut().zip(["frost", "tint", "refraction", "saturation", "surface"]) {
            *value = v["glass"][name].as_u64().map_or(*value, |n| n.min(100) as u8);
        }
        let german = v["language"].as_str().is_some_and(|l| l == "de" || l.starts_with("de-"));
        Some(Host {
            look: Look {
                mode,
                material: Material::deserialize(&v["material"]).unwrap_or(Material::Solid),
                glass,
                lang: if german { Lang::German } else { Lang::English },
                ..DEFAULT
            },
            palette: Palette::of(mode != Mode::Light, mode == Mode::Black).with(&v["colors"]),
            font: v["font"].as_str().filter(|f| !f.is_empty()).map(String::from),
            text: v["text_percent"].as_f64().map_or(1.0, |p| p.clamp(50.0, 200.0) as f32 / 100.0),
        })
    }
}

/// Als Add-on liegt die Datei neben den Ordnern der Add-ons; Rusty-Files nennt sie beim Start auch selbst.
fn addon_file() -> Option<PathBuf> {
    let named = std::env::var_os("RUSTYFILES_LOOK").filter(|v| !v.is_empty()).map(PathBuf::from);
    named.or_else(|| Some(crate::update::addon_dir()?.parent()?.join("look.json")))
}

/// Folgt der Datei `file`, ohne sie der des Add-ons. Gibt es keine, gilt das eigene Aussehen.
pub fn follow(file: Option<PathBuf>) {
    let file = file.or_else(addon_file);
    {
        let mut now = FILE.lock().unwrap();
        if now.as_ref().map(|f| &f.0) == file.as_ref() && now.is_some() {
            drop(now);
            poll();
            return;
        }
        *now = file.map(|f| (f, None));
        *HOST.write().unwrap() = None;
    }
    if !poll() {
        apply(&get());
    }
}

/// Liest die Datei neu, wenn sie sich geändert hat; `true`, wenn jetzt etwas anderes gilt. Blockiert kurz.
pub fn poll() -> bool {
    let mut now = FILE.lock().unwrap();
    let Some((file, seen)) = now.as_mut() else { return false };
    let stamp = std::fs::metadata(&*file).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
    if stamp.is_none() || stamp == *seen {
        return false;
    }
    let Some(host) = std::fs::read(&*file).ok().and_then(|t| Host::parse(&t)) else { return false };
    *seen = stamp;
    *HOST.write().unwrap() = Some(Arc::new(host));
    apply(&get());
    true
}

/// Das Aussehen von Rusty-Files, solange RustRack ihm folgt
pub fn host() -> Option<Arc<Host>> {
    HOST.read().unwrap().clone()
}
/// Geändert, aber noch nicht in der Datei
static UNSAVED: AtomicBool = AtomicBool::new(false);

fn parse(text: &[u8]) -> Look {
    fn get<T: DeserializeOwned>(v: &Value, key: &str, default: T) -> T {
        v.get(key).and_then(|v| T::deserialize(v).ok()).unwrap_or(default)
    }
    let v: Value = serde_json::from_slice(text).unwrap_or_default();
    Look {
        mode: get(&v, "mode", DEFAULT.mode),
        material: get(&v, "material", DEFAULT.material),
        menu: get(&v, "menu", DEFAULT.menu),
        glass: get(&v, "glass", DEFAULT.glass).map(|n: u8| n.min(100)),
        flat_maximized: get(&v, "flat_maximized", DEFAULT.flat_maximized),
        freeze_behind: get(&v, "freeze_behind", DEFAULT.freeze_behind),
        lang: get(&v, "lang", DEFAULT.lang),
    }
}

/// Einmal beim Start
pub fn load() {
    let text = crate::store::dir().ok().and_then(|d| std::fs::read(d.join("look.json")).ok()).unwrap_or_default();
    let l = parse(&text);
    *LOOK.write().unwrap() = l;
    follow(None);
}

/// Was gerade gilt
pub fn get() -> Look {
    host().map_or_else(own, |h| h.look)
}

fn own() -> Look {
    *LOOK.read().unwrap()
}

/// Gilt sofort; in die Datei kommt es mit [`save`].
pub fn set(l: Look) {
    *LOOK.write().unwrap() = l;
    UNSAVED.store(true, Ordering::Relaxed);
    apply(&l);
}

pub fn save() {
    if !UNSAVED.swap(false, Ordering::Relaxed) {
        return;
    }
    let write = || -> anyhow::Result<()> {
        let dir = crate::store::dir()?;
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("look.json.neu");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&own())?)?;
        Ok(std::fs::rename(&tmp, dir.join("look.json"))?)
    };
    if let Err(e) = write() {
        eprintln!("Aussehen nicht gespeichert: {e:#}");
    }
}

fn apply(l: &Look) {
    lang::set(l.lang);
    #[cfg(windows)]
    {
        let [frost, tint, refraction, saturation, _] = l.glass.map(f32::from);
        rf_glass::set_look(rf_glass::LookParams { frost, tint, refraction, saturation });
        rf_glass::set_flat_maximized(l.flat_maximized);
        rf_glass::set_freeze_when_behind(l.freeze_behind);
    }
}

/// Mica und Acryl gibt es ab Windows 11 22H2.
#[cfg(windows)]
pub fn build() -> u32 {
    use std::sync::OnceLock;
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::w;
    static BUILD: OnceLock<u32> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let (mut buf, mut len) = ([0u16; 16], 32u32);
        let key = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key, w!("CurrentBuildNumber"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut len)) };
        if r.is_ok() { String::from_utf16_lossy(&buf).trim_end_matches('\0').parse().unwrap_or(0) } else { 0 }
    })
}

#[cfg(not(windows))]
pub fn build() -> u32 {
    0
}

pub fn materials() -> bool {
    build() >= 22621
}

impl Look {
    pub fn wants_glass(&self) -> bool {
        cfg!(windows) && self.material == Material::Glass && self.mode != Mode::Black
    }

    /// Was das Hauptfenster von Windows verlangt, solange kein Glas darauf liegt
    pub fn window_material(&self) -> WindowBackgroundAppearance {
        use WindowBackgroundAppearance::*;
        match self.material {
            _ if self.mode == Mode::Black || !materials() => Opaque,
            Material::Mica => MicaBackdrop,
            Material::MicaAlt => MicaAltBackdrop,
            Material::Acrylic => Blurred,
            Material::Solid | Material::Glass => Opaque,
        }
    }

    /// (mit eigenem Glas, Material von Windows) für ein Pop-up-Menü; `glass`: Das Hauptfenster zeigt gerade Glas.
    pub fn menu_material(&self, glass: bool) -> (bool, WindowBackgroundAppearance) {
        use WindowBackgroundAppearance::*;
        let liquid = cfg!(windows) && (self.menu == MenuMaterial::Glass || self.menu == MenuMaterial::Automatic && glass);
        match self.menu {
            _ if liquid => (true, Transparent),
            _ if self.mode == Mode::Black || !materials() => (false, Opaque),
            MenuMaterial::Mica => (false, MicaBackdrop),
            MenuMaterial::MicaAlt => (false, MicaAltBackdrop),
            MenuMaterial::Acrylic | MenuMaterial::Automatic => (false, Blurred),
            MenuMaterial::Solid | MenuMaterial::Glass => (false, Opaque),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_value_does_not_cost_the_others() {
        let l = parse(br#"{"mode":"black","material":"plasma","glass":[1,2,3,4,200],"lang":"english"}"#);
        assert_eq!((l.mode, l.material, l.glass, l.lang), (Mode::Black, Material::Glass, [1, 2, 3, 4, 100], Lang::English));
        assert_eq!(parse(b"kaputt"), DEFAULT);
        assert_eq!(parse(&serde_json::to_vec(&l).unwrap()), l);
    }

    #[test]
    fn the_look_of_rusty_files_is_read() {
        let text = br##"{"version":1,"theme":"light","language":"de-DE","font":"Arial","text_percent":125,"material":"mica_alt","glass":null,
            "neu":1,"colors":{"window":"#20202066","accent":"#29F7FF","text":"kaputt","card":"#FFFFFF80"}}"##;
        let h = Host::parse(text).unwrap();
        assert_eq!((h.look.mode, h.look.material, h.look.lang, h.look.glass), (Mode::Light, Material::MicaAlt, Lang::German, GLASS_DEFAULT));
        assert_eq!((h.font.as_deref(), h.text), (Some("Arial"), 1.25));
        let own = Palette::of(false, false);
        assert_eq!((h.palette.accent, h.palette.text, h.palette.card_bg.a), (gpui_kit::rgb(0x29F7FF).into(), own.text, 1.0));
        assert!((h.palette.window_bg.a - 0.4).abs() < 0.01);
        assert!(Host::parse(br#"{"version":2,"theme":"dark"}"#).is_none() && Host::parse(b"{\"vers").is_none());
    }

    #[test]
    fn black_has_no_material() {
        let l = Look { mode: Mode::Black, ..DEFAULT };
        assert!(!l.wants_glass());
        assert_eq!(l.window_material(), WindowBackgroundAppearance::Opaque);
        assert_eq!(l.menu_material(false), (false, WindowBackgroundAppearance::Opaque));
    }
}
