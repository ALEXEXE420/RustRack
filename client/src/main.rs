#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod accounts;
mod app;
mod assistants;
mod connect;
mod consoles;
mod dock;
mod editor;
mod files;
mod format;
mod glass;
mod keys;
mod lang;
mod lang_en;
mod link;
#[cfg(test)]
mod live_tests;
mod look;
mod mcp;
mod menu;
mod remote;
mod rfb;
mod rows;
mod screen;
mod services;
mod settings;
mod sftp;
mod store;
mod tasks;
mod terminal;
mod theme;
mod update;
mod widgets;
mod workspace;

use gpui_kit::component::TitleBar;
use gpui_kit::*;

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    // So startet Rusty-Files das Add-on: noch ohne sichtbares Fenster
    let docked = arg == "--docked";
    match arg.as_str() {
        "--mcp" => std::process::exit(mcp::relay()),
        // Für das Rechtsklick-Menü von Rusty-Files: nur Kennung und Name, keine Anmeldedaten
        "--servers" => {
            let all = store::Store::load().unwrap_or_default().servers;
            println!("{}", serde_json::to_string(&dock::names(&all)).unwrap_or_default());
            return;
        }
        // Rusty-Files entfernt das Add-on
        "--uninstall" => return assistants::forget_addon(),
        // Die vorige Fassung beendet sich gerade erst
        update::RESTART => {}
        _ if dock::running(!docked) => return,
        _ => {}
    }
    update::clean_up();
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        look::load();
        cx.background_spawn(async { assistants::follow_addon() }).detach();
        keys::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1180.), px(760.)), cx)),
            window_min_size: Some(size(px(760.), px(480.))),
            show: !docked,
            focus: !docked,
            ..TitleBar::window_options()
        };
        let opened = cx.open_window_sync(options, |window, cx| {
            window.set_window_title("RustRack");
            let view = cx.new(|cx| app::App::new(docked, window, cx));
            cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
        });
        if let Err(e) = opened {
            eprintln!("Fenster nicht geöffnet: {e:#}");
            cx.quit();
            return;
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                look::save();
                cx.quit();
            }
        })
        .detach();
        if !docked {
            cx.activate(true);
        }
    });
}
