//! RustRack als Add-on von Rusty-Files: Das eine RustRack-Fenster liegt dort ohne Rahmen über dem Inhaltsbereich.
//!
//! Rusty-Files spricht über einen Kanal, den nur derselbe Benutzer erreicht, je Zeile ein JSON-Objekt. RustRack meldet darauf, wie es
//! gerade dasteht. Wohin das Fenster kommt und wem es gehört, setzt Rusty-Files selbst: Nur so folgt es dort ohne Verzug, und nur so
//! ist es gelöst, bevor ein Rusty-Files-Fenster zugeht. Hochgeladen wird auf Zuruf nichts, das bestätigt der Nutzer hier.

use crate::link::RUNTIME;
use crate::look::Look;
use crate::store::Server;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui_kit::Window;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;

/// Was Rusty-Files will
#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Wish {
    /// Einbetten. Ein eigenes Fenster wird nur mit `take` hereingeholt, das hat der Nutzer dann angeklickt.
    Dock {
        /// Das Aussehen von Rusty-Files: Eingebettet gilt es statt des eigenen.
        look: Look,
        #[serde(default)]
        take: bool,
    },
    /// Die Seite ist nicht mehr zu sehen; Verbindungen und Konsolen laufen weiter.
    Hide,
    /// Als eigenes Fenster zeigen
    Own,
    /// Diese Dateien sollen auf den Server mit dieser ID
    Upload { server: String, files: Vec<PathBuf> },
}

pub enum Msg {
    Wish(Wish),
    /// Verbindung beendet: Rusty-Files ist zu.
    Gone,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    #[default]
    Own,
    Docked,
    Hidden,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
struct State {
    place: Place,
    window: isize,
    servers: Vec<Name>,
}

/// Was Rusty-Files von einem Server wissen darf, für das Menü „Auf Server hochladen“
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Name {
    id: String,
    name: String,
}

pub fn names(all: &[Server]) -> Vec<Name> {
    all.iter().map(|s| Name { id: s.id.clone(), name: s.name.clone() }).collect()
}

pub fn set_servers(all: &[Server]) {
    change(|s| s.servers = names(all));
}

fn change(f: impl FnOnce(&mut State)) {
    STATE.send_if_modified(|s| {
        let old = s.clone();
        f(s);
        *s != old
    });
}

static STATE: LazyLock<watch::Sender<State>> = LazyLock::new(|| watch::channel(State::default()).0);
static DOCKED: AtomicBool = AtomicBool::new(false);

/// Gehört das Fenster gerade zu Rusty-Files (gezeigt oder versteckt)?
pub fn docked() -> bool {
    DOCKED.load(Ordering::Relaxed)
}

pub fn place() -> Place {
    STATE.borrow().place
}

/// Stellt das Fenster um und sagt es Rusty-Files. Gezeigt wird es eingebettet erst von dort, an der richtigen Stelle.
pub fn go(place: Place, window: &Window) {
    let was = DOCKED.swap(place != Place::Own, Ordering::Relaxed);
    let hwnd = crate::glass::hwnd_of(window);
    #[cfg(windows)]
    if was != docked() {
        frame::set(hwnd, docked());
    }
    #[cfg(not(windows))]
    let _ = was;
    change(|s| (s.place, s.window) = (place, hwnd));
}

/// Hört auf Rusty-Files. Die Zahl unterscheidet mehrere Verbindungen.
pub fn serve() -> UnboundedReceiver<(u64, Msg)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (tx, rx) = unbounded();
    RUNTIME.spawn(async move {
        loop {
            match channel::accept().await {
                Ok(s) => drop(tokio::spawn(talk(s, NEXT.fetch_add(1, Ordering::Relaxed), tx.clone()))),
                // Nach einem Update gibt die vorige Fassung den Namen erst mit ihrem Ende frei
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    });
    rx
}

async fn talk(s: impl AsyncRead + AsyncWrite, id: u64, tx: UnboundedSender<(u64, Msg)>) {
    let (r, mut w) = tokio::io::split(s);
    let mut lines = BufReader::new(r).lines();
    let mut state = STATE.subscribe();
    state.mark_changed();
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                // Unbekanntes kommt von einem neueren Rusty-Files und bleibt ohne Wirkung
                Ok(Some(l)) => if let Ok(wish) = serde_json::from_str(&l) {
                    let _ = tx.unbounded_send((id, Msg::Wish(wish)));
                },
                _ => break,
            },
            _ = state.changed() => {
                let line = serde_json::to_string(&*state.borrow_and_update()).unwrap_or_default() + "\n";
                if w.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = tx.unbounded_send((id, Msg::Gone));
}

/// Läuft RustRack schon? Dann genügt ein Fenster: `show` holt es nach vorn. Zwei würden sich die Server-Liste überschreiben.
pub fn running(show: bool) -> bool {
    RUNTIME.block_on(async {
        let ask = async {
            let (r, mut w) = tokio::io::split(channel::connect().await?);
            if show {
                #[cfg(windows)]
                let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(u32::MAX) };
                w.write_all(b"{\"do\":\"own\"}\n").await?;
            }
            BufReader::new(r).lines().next_line().await
        };
        matches!(tokio::time::timeout(Duration::from_secs(2), ask).await, Ok(Ok(Some(_))))
    })
}

#[cfg(windows)]
mod frame {
    use std::sync::Mutex;
    use windows::Win32::Foundation::{HANDLE, HWND};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;

    /// Stil des eigenen Fensters, solange es eingebettet ist
    static NORMAL: Mutex<Option<(isize, isize)>> = Mutex::new(None);
    /// Mindestgröße für `gpui`: Breite und Höhe je 16 Bit. Der Platz in Rusty-Files darf kleiner sein als ein eigenes Fenster.
    const SMALL: isize = 1 << 16 | 1;

    pub fn set(hwnd: isize, docked: bool) {
        let h = HWND(hwnd as *mut _);
        let refresh = SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;
        let mut normal = NORMAL.lock().unwrap();
        unsafe {
            if docked {
                if IsZoomed(h).as_bool() || IsIconic(h).as_bool() {
                    let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                }
                let _ = ShowWindow(h, SW_HIDE);
                let (style, ex) = (GetWindowLongPtrW(h, GWL_STYLE), GetWindowLongPtrW(h, GWL_EXSTYLE));
                *normal = Some((style & !(WS_VISIBLE.0 as isize), ex));
                let off = (WS_OVERLAPPEDWINDOW.0 | WS_VISIBLE.0) as isize;
                SetWindowLongPtrW(h, GWL_STYLE, style & !off | WS_POPUP.0 as isize);
                SetWindowLongPtrW(h, GWL_EXSTYLE, ex & !(WS_EX_APPWINDOW.0 as isize) | WS_EX_TOOLWINDOW.0 as isize);
                let _ = SetPropW(h, w!("rustyfiles.MinSize"), Some(HANDLE(SMALL as *mut _)));
                let _ = SetWindowPos(h, None, 0, 0, 0, 0, refresh | SWP_NOMOVE | SWP_NOSIZE);
            } else if let Some((style, ex)) = normal.take() {
                let _ = ShowWindow(h, SW_HIDE);
                SetWindowLongPtrW(h, GWLP_HWNDPARENT, 0);
                SetWindowLongPtrW(h, GWL_STYLE, style);
                SetWindowLongPtrW(h, GWL_EXSTYLE, ex);
                let _ = RemovePropW(h, w!("rustyfiles.MinSize"));
                // Mitten auf den Bildschirm, auf dem es eben noch eingebettet war
                let k = |n: i32| n * windows::Win32::UI::HiDpi::GetDpiForWindow(h) as i32 / 96;
                let mut m = windows::Win32::Graphics::Gdi::MONITORINFO { cbSize: 40, ..Default::default() };
                let monitor = windows::Win32::Graphics::Gdi::MonitorFromWindow(h, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
                let _ = windows::Win32::Graphics::Gdi::GetMonitorInfoW(monitor, &mut m);
                let a = m.rcWork;
                let (cx, cy) = (k(1180).min(a.right - a.left), k(760).min(a.bottom - a.top));
                let _ = SetWindowPos(h, None, (a.left + a.right - cx) / 2, (a.top + a.bottom - cy) / 2, cx, cy, refresh);
                let _ = ShowWindow(h, SW_SHOWNORMAL);
            }
        }
    }
}

#[cfg(windows)]
mod channel {
    use std::sync::Mutex;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

    fn name() -> String {
        crate::mcp::pipe_name("fenster")
    }

    static NEXT: Mutex<Option<NamedPipeServer>> = Mutex::new(None);

    // Rechte wie beim Kanal für Assistenten: nur derselbe Benutzer und Administratoren
    fn create(first: bool) -> std::io::Result<NamedPipeServer> {
        ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true).create(name())
    }

    pub async fn accept() -> std::io::Result<NamedPipeServer> {
        let ready = NEXT.lock().unwrap().take();
        let pipe = match ready {
            Some(p) => p,
            None => create(true)?,
        };
        pipe.connect().await?;
        *NEXT.lock().unwrap() = Some(create(false)?);
        Ok(pipe)
    }

    pub async fn connect() -> std::io::Result<NamedPipeClient> {
        for _ in 0..20 {
            match ClientOptions::new().open(name()) {
                Err(e) if e.raw_os_error() == Some(231) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                r => return r,
            }
        }
        ClientOptions::new().open(name())
    }
}

/// Rusty-Files bettet nur unter Windows ein.
#[cfg(not(windows))]
mod channel {
    pub async fn accept() -> std::io::Result<tokio::io::DuplexStream> {
        std::future::pending().await
    }
    pub async fn connect() -> std::io::Result<tokio::io::DuplexStream> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::Lang;
    use crate::look::{MenuMaterial, Mode};
    use futures::StreamExt;

    #[tokio::test]
    async fn wishes_arrive_and_the_end_is_told() {
        let (tx, mut rx) = unbounded();
        let (me, other) = tokio::io::duplex(4096);
        tokio::spawn(talk(other, 7, tx));
        let (r, mut w) = tokio::io::split(me);
        let mut r = BufReader::new(r).lines();
        assert_eq!(r.next_line().await.unwrap().unwrap(), r#"{"place":"own","window":0,"servers":[]}"#);
        w.write_all(b"kaputt\n{\"do\":\"morgen\"}\n{\"do\":\"dock\",\"look\":{\"mode\":\"black\",\"menu\":\"neu\",\"lang\":\"english\"}}\n").await.unwrap();
        w.write_all(br#"{"do":"upload","server":"a","files":["C:\\x y\\\u00e4.txt"]}"#).await.unwrap();
        w.write_all(b"\n").await.unwrap();
        let mut next = async || match rx.next().await.unwrap() {
            (7, Msg::Wish(w)) => Some(w),
            _ => None,
        };
        let Some(Wish::Dock { look, take: false }) = next().await else { panic!("kein Einbetten") };
        assert_eq!((look.mode, look.menu, look.lang), (Mode::Black, MenuMaterial::Automatic, Lang::English));
        assert_eq!(next().await, Some(Wish::Upload { server: "a".into(), files: vec![r"C:\x y\ä.txt".into()] }));
        drop((r, w));
        assert_eq!(next().await, None);
    }
}
