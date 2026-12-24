//! Farben: dieselbe Palette wie im Datei-Explorer rustyfiles (MIT, Özer Güzel), mit den dünnen Schleiern über HyperGlass.

use crate::glass;
use crate::look::{self, Mode};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

#[derive(Clone, Copy)]
pub struct Palette {
    pub window_bg: Hsla,
    pub content_bg: Hsla,
    /// Deckend, für Dialoge und Menüs über anderem Inhalt
    pub card_bg: Hsla,
    pub tile_bg: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub text_secondary: Hsla,
    pub text_tertiary: Hsla,
    pub accent: Hsla,
    pub accent_text: Hsla,
    pub hover: Hsla,
    pub pressed: Hsla,
    pub selection: Hsla,
    pub danger: Hsla,
    pub ok: Hsla,
    pub warn: Hsla,
}

/// Schriftgröße in Pixeln; folgt der Textgröße von Rusty-Files.
pub fn pt(size: f32) -> Pixels {
    px(size * look::host().map_or(1.0, |h| h.text))
}

fn hexa(c: u32, a: f32) -> Hsla {
    let mut h: Hsla = rgb(c).into();
    h.a = a;
    h
}

/// `#RRGGBB` oder `#RRGGBBAA`
fn parse_color(s: &str) -> Option<Hsla> {
    let h = s.strip_prefix('#').filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let n = u32::from_str_radix(h, 16).ok()?;
    match h.len() {
        6 => Some(rgb(n).into()),
        8 => Some(rgba(n).into()),
        _ => None,
    }
}

/// Deckkraft von `window_bg` und `content_bg` über dem Glas für den Regler „Schleier“ (Werte aus rustyfiles): 50 ist die Vorgabe,
/// 0 gar kein Schleier, 100 so dicht wie über Mica.
fn glass_washes(dark: bool, veil: u8) -> (f32, f32) {
    let ((w50, c50), (w100, c100)) = if dark { ((0.18, 0.22), (0.40, 0.45)) } else { ((0.20, 0.35), (0.30, 0.50)) };
    let v = f32::from(veil.min(100)) / 50.0;
    let mix = |mid: f32, full: f32| if v <= 1.0 { mid * v } else { mid + (full - mid) * (v - 1.0) };
    (mix(w50, w100), mix(c50, c100))
}

impl Palette {
    /// Die Farben für den gewählten Modus und das, was gerade hinter dem Hauptfenster liegt
    pub fn current(cx: &App) -> Palette {
        let look = look::get();
        let dark = cx.theme().mode.is_dark();
        let mut p = Palette::solid(cx);
        if crate::dock::docked() {
            (p.window_bg.a, p.content_bg.a) = (0., 0.);
            return p;
        }
        if look.mode == Mode::Black {
            return p;
        }
        if let Some(h) = look::host() {
            // Diese Farben sind schon so durchsichtig, wie es zum Material gehört
            if glass::shown() || glass::acrylic_instead() || look.window_material() != WindowBackgroundAppearance::Opaque {
                p.window_bg.a = h.palette.window_bg.a;
            }
            return p;
        }
        if glass::shown() {
            (p.window_bg.a, p.content_bg.a) = glass_washes(dark, look.glass[4]);
        } else if look.window_material() != WindowBackgroundAppearance::Opaque {
            p.window_bg.a = if dark { 0.40 } else { 0.30 };
        }
        p
    }

    /// Dieselben Farben für ein deckendes Fenster
    pub fn solid(cx: &App) -> Palette {
        Palette::base(cx.theme().mode.is_dark(), look::get().mode == Mode::Black)
    }

    /// Die Farben von Rusty-Files, solange RustRack ihm folgt, sonst die eigenen
    pub fn base(dark: bool, black: bool) -> Palette {
        match look::host() {
            Some(h) => Palette { window_bg: Hsla { a: 1.0, ..h.palette.window_bg }, ..h.palette },
            None => Palette::of(dark, black),
        }
    }

    /// Setzt die Farben ein, die in `look.json` stehen; was dort fehlt oder kaputt ist, bleibt.
    pub fn with(mut self, colors: &serde_json::Value) -> Palette {
        for (name, slot) in [
            ("window", &mut self.window_bg),
            ("content", &mut self.content_bg),
            ("card", &mut self.card_bg),
            ("text", &mut self.text),
            ("text_secondary", &mut self.text_secondary),
            ("text_tertiary", &mut self.text_tertiary),
            ("border", &mut self.border),
            ("accent", &mut self.accent),
            ("accent_text", &mut self.accent_text),
            ("hover", &mut self.hover),
            ("pressed", &mut self.pressed),
            ("selection", &mut self.selection),
            ("danger", &mut self.danger),
        ] {
            if let Some(c) = colors[name].as_str().and_then(parse_color) {
                *slot = c;
            }
        }
        // Dialoge und Menüs liegen über anderem Inhalt
        self.card_bg.a = 1.0;
        self
    }

    pub fn of(dark: bool, black: bool) -> Palette {
        let accent = accent(dark);
        if black {
            return Palette {
                window_bg: hexa(0x000000, 1.0),
                content_bg: hexa(0x000000, 1.0),
                card_bg: hexa(0x0A0A0A, 1.0),
                tile_bg: hexa(0xFFFFFF, 0.04),
                border: hexa(0xFFFFFF, 0.14),
                text: hexa(0xFFFFFF, 1.0),
                text_secondary: hexa(0xFFFFFF, 0.72),
                hover: hexa(0xFFFFFF, 0.08),
                pressed: hexa(0xFFFFFF, 0.12),
                ..Palette::of(true, false)
            };
        }
        if dark {
            Palette {
                window_bg: hexa(0x202020, 1.0),
                content_bg: hexa(0x141414, 0.45),
                card_bg: hexa(0x2C2C2C, 1.0),
                tile_bg: hexa(0xFFFFFF, 0.0512),
                border: hexa(0xFFFFFF, 0.08),
                text: hexa(0xFFFFFF, 0.94),
                text_secondary: hexa(0xFFFFFF, 0.70),
                text_tertiary: hexa(0xFFFFFF, 0.50),
                accent: hexa(accent, 1.0),
                accent_text: hexa(0x000000, 0.90),
                hover: hexa(0xFFFFFF, 0.06),
                pressed: hexa(0xFFFFFF, 0.10),
                selection: hexa(0xFFFFFF, 0.11),
                danger: hexa(0xFF99A4, 1.0),
                ok: hexa(0x6CCB5F, 1.0),
                warn: hexa(0xFCB040, 1.0),
            }
        } else {
            Palette {
                window_bg: hexa(0xF3F3F3, 1.0),
                content_bg: hexa(0xFFFFFF, 0.50),
                card_bg: hexa(0xFBFBFB, 1.0),
                tile_bg: hexa(0xFFFFFF, 0.55),
                border: hexa(0x000000, 0.08),
                text: hexa(0x000000, 0.90),
                text_secondary: hexa(0x000000, 0.65),
                text_tertiary: hexa(0x000000, 0.50),
                accent: hexa(accent, 1.0),
                accent_text: hexa(0xFFFFFF, 1.0),
                hover: hexa(0x000000, 0.04),
                pressed: hexa(0x000000, 0.07),
                selection: hexa(0x000000, 0.08),
                danger: hexa(0xC42B1C, 1.0),
                ok: hexa(0x0F7B0F, 1.0),
                warn: hexa(0x9D5D00, 1.0),
            }
        }
    }

    pub fn dark(&self) -> bool {
        self.text.l > 0.5
    }

    /// Fläche eines Pop-up-Menüs über Mica oder Acryl; `opaque`: ohne Material
    pub fn menu_fill(&self, opaque: bool) -> Hsla {
        Hsla { a: if opaque { 1.0 } else { 0.8 }, ..self.card_bg }
    }

    /// Fläche eines Menüs aus Glas; `plain`: Das Glas fehlt (noch), also fast deckend
    pub fn menu_glass(&self, plain: bool) -> Hsla {
        match (self.dark(), plain) {
            (true, true) => hexa(0x1C1C1E, 0.96),
            (false, true) => hexa(0xF5F5F7, 0.96),
            (true, false) => hexa(0x000000, 0.28),
            (false, false) => hexa(0xFFFFFF, 0.45),
        }
    }

    /// Heatmap wie in TaskPulse: je größer der Anteil, desto kräftiger das Orange.
    pub fn heat(&self, share: f32) -> Hsla {
        let t = share.clamp(0.0, 1.0);
        if t < 0.01 { transparent_black() } else { hexa(0xF08A00, 0.10 + 0.45 * t.sqrt()) }
    }
}

/// Die Akzentfarbe, die der Nutzer in Windows gewählt hat: im dunklen Design deren helle, im hellen deren dunkle Stufe.
#[cfg(windows)]
fn accent(dark: bool) -> u32 {
    use std::sync::OnceLock;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW};
    use windows::core::w;
    static PALETTE: OnceLock<Option<[u8; 32]>> = OnceLock::new();
    let p = PALETTE.get_or_init(|| {
        let (mut buf, mut len) = ([0u8; 32], 32u32);
        let r = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent"),
                w!("AccentPalette"),
                RRF_RT_REG_BINARY,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        (r.is_ok() && len == 32).then_some(buf)
    });
    match p {
        Some(b) => {
            let i = if dark { 1 } else { 4 } * 4;
            u32::from_be_bytes([0, b[i], b[i + 1], b[i + 2]])
        }
        None => fallback_accent(dark),
    }
}

#[cfg(not(windows))]
fn accent(dark: bool) -> u32 {
    fallback_accent(dark)
}

fn fallback_accent(dark: bool) -> u32 {
    if dark { 0x60CDFF } else { 0x005FB8 }
}

#[cfg(test)]
mod tests {
    use super::{Palette, glass_washes, hexa};

    #[test]
    fn veil() {
        assert_eq!(glass_washes(true, 0), (0.0, 0.0));
        assert_eq!(glass_washes(true, 50), (0.18, 0.22));
        let (w, c) = glass_washes(false, 100);
        assert!((w - 0.30).abs() < 1e-6 && (c - 0.50).abs() < 1e-6);
        assert_eq!(Palette::of(true, true).window_bg, hexa(0x000000, 1.0));
    }
}
