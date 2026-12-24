//! Aussehen und Sprache: was in den Einstellungen gewählt ist. Steht in einer eigenen Datei neben der Server-Liste; ein unbekannter
//! oder kaputter Wert wird zur Vorgabe, die anderen bleiben. Auswahl und Werte folgen rustyfiles (MIT, Özer Güzel).

use crate::lang::{self, Lang};
use gpui_kit::WindowBackgroundAppearance;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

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
/// Das Aussehen von Rusty-Files, solange RustRack dort eingebettet ist. In die Datei kommt es nie.
static HOST: RwLock<Option<Look>> = RwLock::new(None);
/// Geändert, aber noch nicht in der Datei
static UNSAVED: AtomicBool = AtomicBool::new(false);

impl<'de> Deserialize<'de> for Look {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Look, D::Error> {
        Ok(Look::read(&serde_json::Value::deserialize(d)?))
    }
}

fn parse(text: &[u8]) -> Look {
    Look::read(&serde_json::from_slice(text).unwrap_or_default())
}

/// Einmal beim Start
pub fn load() {
    let text = crate::store::dir().ok().and_then(|d| std::fs::read(d.join("look.json")).ok()).unwrap_or_default();
    let l = parse(&text);
    *LOOK.write().unwrap() = l;
    apply(&l);
}

/// Was gerade gilt
pub fn get() -> Look {
    HOST.read().unwrap().unwrap_or_else(own)
}

fn own() -> Look {
    *LOOK.read().unwrap()
}

/// Eingebettet gilt das Aussehen von Rusty-Files, mit `None` wieder das eigene.
pub fn set_host(l: Option<Look>) {
    *HOST.write().unwrap() = l;
    apply(&get());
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
    fn read(v: &serde_json::Value) -> Look {
        fn get<T: DeserializeOwned>(v: &serde_json::Value, key: &str, default: T) -> T {
            v.get(key).and_then(|v| T::deserialize(v).ok()).unwrap_or(default)
        }
        Look {
            mode: get(v, "mode", DEFAULT.mode),
            material: get(v, "material", DEFAULT.material),
            menu: get(v, "menu", DEFAULT.menu),
            glass: get(v, "glass", DEFAULT.glass).map(|n: u8| n.min(100)),
            flat_maximized: get(v, "flat_maximized", DEFAULT.flat_maximized),
            freeze_behind: get(v, "freeze_behind", DEFAULT.freeze_behind),
            lang: get(v, "lang", DEFAULT.lang),
        }
    }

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
    fn black_has_no_material() {
        let l = Look { mode: Mode::Black, ..DEFAULT };
        assert!(!l.wants_glass());
        assert_eq!(l.window_material(), WindowBackgroundAppearance::Opaque);
        assert_eq!(l.menu_material(false), (false, WindowBackgroundAppearance::Opaque));
    }
}
