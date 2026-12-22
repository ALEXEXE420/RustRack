//! Packt beim Release-Bau (`RUSTRACK_EMBED_AGENTS=1`, setzt tools/build.ps1) die fertigen Agent-Dateien in das Programm. So
//! ist RustRack eine einzige Datei, und ein Update tauscht Client und Agent immer zusammen.

use std::fmt::Write;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=RUSTRACK_EMBED_AGENTS");
    let mut list = String::from("static AGENTS: &[(&str, &[u8])] = &[");
    if std::env::var_os("RUSTRACK_EMBED_AGENTS").is_some() {
        let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../target");
        for arch in ["x86_64", "aarch64"] {
            let file = root.join(format!("{arch}-unknown-linux-musl/release/rustrack-agent"));
            println!("cargo:rerun-if-changed={}", file.display());
            let file = file.canonicalize().expect("erst den Agent bauen: tools/build.ps1");
            write!(list, "(\"rustrack-agent-{arch}\", include_bytes!(r\"{}\")),", file.display()).unwrap();
        }
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("agents.rs");
    std::fs::write(out, list + "];").unwrap();

    // Symbol der EXE; GPUI nimmt das mit der Nummer 1 auch für Fenster und Taskleiste
    println!("cargo:rerun-if-changed=icon.ico");
    println!("cargo:rerun-if-changed=icon.rc");
    embed_resource::compile_for("icon.rc", ["rustrack"], embed_resource::NONE).manifest_optional().expect("Symbol einbetten");
}
