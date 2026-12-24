//! HyperGlass am Hauptfenster: Anbindung an `rf-glass` aus rustyfiles (MIT, Özer Güzel). Außerhalb von Windows gibt es kein Glas.

use crate::look;
use gpui_kit::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
pub fn hwnd_of(window: &Window) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

#[cfg(not(windows))]
pub fn hwnd_of(_: &Window) -> isize {
    0
}

/// Zeigt das Hauptfenster gerade Glas? Die Reiter fragen das bei jedem Zeichnen.
static SHOWN: AtomicBool = AtomicBool::new(false);

pub fn shown() -> bool {
    SHOWN.load(Ordering::Relaxed)
}

/// Rusty-Files nimmt Acryl, wenn das Glas nicht startet; wer ihm folgt, auch.
static ACRYLIC: AtomicBool = AtomicBool::new(false);

pub fn acrylic_instead() -> bool {
    ACRYLIC.load(Ordering::Relaxed)
}

#[derive(Default, PartialEq)]
enum State {
    #[default]
    Off,
    /// Die Engine malt noch am ersten Bild
    Waiting(Instant),
    Shown,
    Failed,
}

/// Das Glas eines Fensters; mit dem Wert verschwindet es wieder.
#[derive(Default)]
pub struct Glass {
    hwnd: isize,
    state: State,
    main: bool,
    /// Was das Fenster zuletzt von Windows bekommen hat
    material: Option<WindowBackgroundAppearance>,
}

impl Glass {
    /// Für das Hauptfenster; [`Glass::sync`] schaltet es ein.
    pub fn main(window: &Window) -> Glass {
        Glass { hwnd: hwnd_of(window), state: State::Off, main: true, material: None }
    }

    /// Für ein Pop-up-Menü, gleich eingeschaltet
    pub fn popup(window: &Window, dark: bool) -> Glass {
        let mut g = Glass { hwnd: hwnd_of(window), state: State::Off, main: false, material: None };
        g.attach(dark);
        g
    }

    fn attach(&mut self, dark: bool) {
        #[cfg(windows)]
        if self.hwnd != 0 && rf_glass::attach(self.hwnd, dark) {
            rf_glass::set_freezable(self.hwnd, self.main);
            self.state = State::Waiting(Instant::now());
            return;
        }
        let _ = dark;
        self.detach();
        self.state = State::Failed;
    }

    fn detach(&mut self) {
        #[cfg(windows)]
        if self.hwnd != 0 {
            rf_glass::detach(self.hwnd);
        }
        self.state = State::Off;
        if self.main {
            SHOWN.store(false, Ordering::Relaxed);
        }
    }

    /// Bringt das Hauptfenster auf den Stand der Einstellungen.
    pub fn sync(&mut self, dark: bool, window: &Window) {
        set_dark_mode(self.hwnd, dark);
        let look = look::get();
        // Eingebettet scheint die Fläche von Rusty-Files durch, mit deren Material
        let docked = crate::dock::docked();
        if look.wants_glass() && !docked {
            match self.state {
                State::Waiting(_) | State::Shown => {
                    #[cfg(windows)]
                    rf_glass::set_dark(self.hwnd, dark);
                    return;
                }
                State::Off => self.attach(dark),
                // Erst eine andere Wahl und wieder zurück versucht es noch einmal
                State::Failed => {}
            }
        } else {
            if self.attached() {
                clear_lens(window);
            }
            self.detach();
        }
        let instead = self.state == State::Failed && look::host().is_some() && look::materials();
        ACRYLIC.store(instead, Ordering::Relaxed);
        if instead {
            return self.dress(WindowBackgroundAppearance::Blurred, window);
        }
        self.dress(if docked { WindowBackgroundAppearance::Transparent } else { look.window_material() }, window);
    }

    fn dress(&mut self, material: WindowBackgroundAppearance, window: &Window) {
        use WindowBackgroundAppearance::{Opaque, Transparent};
        if self.material.replace(material) == Some(material) {
            return;
        }
        // „Transparent“ schaltet etwas ein, das Mica und Acryl nicht wieder ausschalten: Sie wären sonst nur durchsichtig
        if material != Transparent {
            window.set_background_appearance(Opaque);
        }
        window.set_background_appearance(material);
        // Acryl verlangt sonst die kleinen Ecken eines Menüs
        #[cfg(windows)]
        if look::build() >= 22000 {
            set_dwm(self.hwnd, windows::Win32::Graphics::Dwm::DWMWA_WINDOW_CORNER_PREFERENCE, 0);
        }
    }

    /// Fragt die Glas-Engine nach ihrem Stand; `true`, wenn sich etwas geändert hat. Erst wenn das erste Bild steht, wird das
    /// Fenster durchsichtig; fällt das Glas aus, wird es wieder deckend.
    pub fn poll(&mut self, window: &Window) -> bool {
        #[cfg(windows)]
        {
            use rf_glass::GlassState::*;
            let State::Waiting(since) = self.state else {
                if self.state == State::Shown && matches!(rf_glass::state(self.hwnd), Failed(_) | Off) {
                    self.fail(window);
                    return true;
                }
                return false;
            };
            match rf_glass::state(self.hwnd) {
                Running => {
                    self.state = State::Shown;
                    if self.main {
                        SHOWN.store(true, Ordering::Relaxed);
                        self.dress(WindowBackgroundAppearance::Transparent, window);
                    }
                    true
                }
                // Dauert es länger, bekommt ein Menü solange eine eigene Fläche
                Starting => !self.main && since.elapsed() >= PATIENCE,
                Failed(_) | Off => {
                    self.fail(window);
                    true
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = window;
            false
        }
    }

    #[cfg(windows)]
    fn fail(&mut self, window: &Window) {
        self.detach();
        self.state = State::Failed;
        if self.main {
            let instead = look::host().is_some() && look::materials();
            ACRYLIC.store(instead, Ordering::Relaxed);
            self.dress(if instead { WindowBackgroundAppearance::Blurred } else { WindowBackgroundAppearance::Opaque }, window);
        }
    }

    pub fn attached(&self) -> bool {
        matches!(self.state, State::Waiting(_) | State::Shown)
    }
    pub fn waiting(&self) -> bool {
        matches!(self.state, State::Waiting(_))
    }
    pub fn failed(&self) -> bool {
        self.state == State::Failed
    }
    /// Braucht das Menü eine eigene, fast deckende Fläche, weil kein Glas da ist?
    pub fn plain(&self) -> bool {
        match self.state {
            State::Shown => false,
            State::Waiting(since) => since.elapsed() >= PATIENCE,
            _ => true,
        }
    }
}

impl Drop for Glass {
    fn drop(&mut self) {
        if self.attached() {
            self.detach();
        }
    }
}

/// So lange darf das Glas eines Menüs auf sich warten lassen
const PATIENCE: Duration = Duration::from_millis(250);

/// Mica und Acryl richten sich danach, nicht nach unseren Farben.
fn set_dark_mode(hwnd: isize, dark: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Dwm::DWMWA_USE_IMMERSIVE_DARK_MODE;
        set_dwm(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, u32::from(dark));
    }
    #[cfg(not(windows))]
    let _ = (hwnd, dark);
}

#[cfg(windows)]
fn set_dwm(hwnd: isize, what: windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE, value: u32) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    if hwnd != 0 {
        // Ältere Windows-Versionen kennen manche Werte nicht; dann bleibt es beim Üblichen
        let _ = unsafe { DwmSetWindowAttribute(HWND(hwnd as *mut _), what, (&raw const value).cast(), 4) };
    }
}

/// Runde Ecken und der dünne Rand von Windows für ein Pop-up-Menü
pub fn style_popup(window: &Window, dark: bool) {
    let hwnd = hwnd_of(window);
    set_dark_mode(hwnd, dark);
    #[cfg(windows)]
    if look::build() >= 22000 {
        use windows::Win32::Graphics::Dwm::{DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE};
        set_dwm(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, 2);
        set_dwm(hwnd, DWMWA_BORDER_COLOR, 0xFFFF_FFFF);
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
