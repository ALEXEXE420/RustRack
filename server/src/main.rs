//! RustRack Agent.
//!
//! `serve`        der Dienst (systemd): lauscht auf einem Unix-Socket, öffnet keinen Netzwerk-Port
//! `bridge`       vom Client per SSH gestartet: verbindet Ein-/Ausgabe mit diesem Socket. Weil die Brücke als der angemeldete
//!                Linux-User läuft, weiß der Dienst vom Kernel (SO_PEERCRED), wer anfragt.
//! `version`      Version und Protokoll, für die Prüfung vor dem Verbinden
//! `init-admin`   beim Einrichten: legt den ersten Admin an
//! `make-admin`   von root (sudo) auf dem Server aufgerufen: macht einen Linux-User zum Admin
//! `desktop`      läuft als eigener User im Dienst rustrack-desktop: VNC-Server und Oberfläche
//! `console`      Hauptprozess der eigenen Dienste: gibt ihrem Befehl ein Terminal (siehe console.rs)
//! `-c BEFEHL`    als Login-Shell von Accounts ohne Konsole (siehe shell.rs)

#[cfg(target_os = "linux")]
mod accounts;
#[cfg(target_os = "linux")]
mod audit;
#[cfg(target_os = "linux")]
mod console;
#[cfg(target_os = "linux")]
mod recording;
#[cfg(target_os = "linux")]
mod screen;
#[cfg(target_os = "linux")]
mod serve;
#[cfg(target_os = "linux")]
mod services;
#[cfg(target_os = "linux")]
mod shell;
#[cfg(target_os = "linux")]
mod sudo;
#[cfg(target_os = "linux")]
mod sys;
#[cfg(target_os = "linux")]
mod tasks;
#[cfg(target_os = "linux")]
mod trail;

fn version() {
    println!("rustrack-agent {} protocol {}", env!("CARGO_PKG_VERSION"), rustrack_shared::PROTOCOL_VERSION);
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
    match (args.get(1).map(String::as_str), args.get(2)) {
        (Some("version"), _) => {
            version();
            Ok(())
        }
        (Some("serve"), _) => serve::serve(),
        (Some("bridge"), _) => serve::bridge(),
        (Some("init-admin"), Some(name)) => accounts::init_admin(name),
        (Some("make-admin"), Some(name)) => accounts::make_admin(name),
        (Some("desktop"), _) => screen::desktop(),
        (Some("console"), Some(command)) => std::process::exit(console::host(command)?),
        (Some("-c"), Some(command)) => shell::run(command),
        // als Login-Shell ohne Befehl: jemand möchte eine Konsole
        (None, _) if args.first().is_some_and(|a| a.starts_with('-')) => {
            eprintln!("Dieser Account hat kein Recht auf die Konsole.");
            std::process::exit(1);
        }
        _ => {
            eprintln!("Aufruf: rustrack-agent serve | bridge | version | make-admin NAME");
            std::process::exit(2);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    version();
    eprintln!("Der Agent läuft nur unter Linux.");
}
