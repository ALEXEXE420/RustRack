//! HyperGlass am Hauptfenster: Anbindung an `rf-glass` aus rustyfiles (MIT, Özer Güzel). Außerhalb von Windows gibt es kein Glas.

use gpui_kit::*;

#[cfg(windows)]
fn hwnd_of(window: &Window) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

/// Das Glas eines Fensters; mit dem Wert verschwindet es wieder.
#[derive(Default)]
pub struct Glass {
    #[cfg(windows)]
    hwnd: isize,
    shown: bool,
}

#[cfg(windows)]
impl Glass {
    pub fn attach(window: &Window, dark: bool) -> Glass {
        let hwnd = hwnd_of(window);
        if hwnd == 0 || !rf_glass::attach(hwnd, dark) {
            return Glass::default();
        }
        rf_glass::set_freezable(hwnd, true);
        Glass { hwnd, shown: false }
    }

    pub fn set_dark(&self, dark: bool) {
        if self.hwnd != 0 {
            rf_glass::set_dark(self.hwnd, dark);
        }
    }

    /// Fragt die Glas-Engine nach ihrem Stand; `true`, wenn sich etwas geändert hat. Erst wenn das erste Bild steht, wird das
    /// Fenster durchsichtig; fällt das Glas aus, wird es wieder deckend.
    pub fn poll(&mut self, window: &Window) -> bool {
        use rf_glass::GlassState::*;
        if self.hwnd == 0 {
            return false;
        }
        match rf_glass::state(self.hwnd) {
            Running if !self.shown => {
                self.shown = true;
                window.set_background_appearance(WindowBackgroundAppearance::Transparent);
                true
            }
            Running | Starting => false,
            Failed(_) | Off => {
                rf_glass::detach(self.hwnd);
                self.hwnd = 0;
                self.shown = false;
                window.set_background_appearance(WindowBackgroundAppearance::Opaque);
                true
            }
        }
    }
}

#[cfg(windows)]
impl Drop for Glass {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            rf_glass::detach(self.hwnd);
        }
    }
}

#[cfg(not(windows))]
impl Glass {
    pub fn attach(_: &Window, _: bool) -> Glass {
        Glass::default()
    }
    pub fn set_dark(&self, _: bool) {}
    pub fn poll(&mut self, _: &Window) -> bool {
        false
    }
}

impl Glass {
    pub fn shown(&self) -> bool {
        self.shown
    }
}

/// Nimmt die Linse weg (nichts ist ausgewählt).
pub fn clear_lens(window: &Window) {
    #[cfg(windows)]
    rf_glass::set_lens(hwnd_of(window), 0, None, true);
    #[cfg(not(windows))]
    let _ = window;
}

/// Liegt in der ausgewählten Zeile der Seitenleiste und sagt der Engine bei jedem Zeichnen, wo sie ist: Dort liegt dann eine
/// Glaslinse, die bei einer neuen Auswahl hinübergleitet.
pub fn lens_probe(key: u64) -> impl IntoElement {
    canvas(
        move |bounds, window, _| {
            #[cfg(windows)]
            {
                let k = window.scale_factor();
                let dev = |b: Bounds<Pixels>| {
                    [f32::from(b.origin.x) * k, f32::from(b.origin.y) * k, f32::from(b.size.width) * k, f32::from(b.size.height) * k]
                };
                let radius = (f32::from(bounds.size.height) / 2.0).min(14.0) * k;
                let spec = rf_glass::LensSpec { key, rect: dev(bounds), clip: dev(window.content_mask().bounds), radius };
                rf_glass::set_lens(hwnd_of(window), 0, Some(spec), true);
            }
            #[cfg(not(windows))]
            let _ = (key, bounds, window);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}
