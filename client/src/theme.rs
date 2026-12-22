//! Farben: dieselbe Palette wie im Datei-Explorer rustyfiles (MIT, Özer Güzel), mit den dünnen Schleiern über HyperGlass.

use gpui_kit::*;

#[derive(Clone, Copy)]
pub struct Palette {
    pub window_bg: Hsla,
    pub content_bg: Hsla,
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

fn hexa(c: u32, a: f32) -> Hsla {
    let mut h: Hsla = rgb(c).into();
    h.a = a;
    h
}

impl Palette {
    /// `glass`: Das Glas ist auf dem Fenster zu sehen, die Flächen darüber dürfen durchscheinen.
    pub fn new(dark: bool, glass: bool) -> Palette {
        let accent = accent(dark);
        if dark {
            Palette {
                window_bg: if glass { hexa(0x202020, 0.18) } else { hexa(0x202020, 1.0) },
                content_bg: if glass { hexa(0x141414, 0.22) } else { hexa(0x141414, 0.45) },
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
                window_bg: if glass { hexa(0xF3F3F3, 0.20) } else { hexa(0xF3F3F3, 1.0) },
                content_bg: if glass { hexa(0xFFFFFF, 0.35) } else { hexa(0xFFFFFF, 0.50) },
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
