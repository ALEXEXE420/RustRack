#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod accounts;
mod app;
mod assistants;
mod connect;
mod consoles;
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
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        std::process::exit(mcp::relay());
    }
    update::clean_up();
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(|cx| {
        gpui_kit::init(cx);
        look::load();
        keys::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1180.), px(760.)), cx)),
            window_min_size: Some(size(px(760.), px(480.))),
            ..TitleBar::window_options()
        };
        let opened = cx.open_window_sync(options, |window, cx| {
            window.set_window_title("RustRack");
            let view = cx.new(|cx| app::App::new(window, cx));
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
        cx.activate(true);
    });
}
