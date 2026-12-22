//! Werkzeug des Herausgebers, benutzt von tools/release.ps1:
//!   sign keygen <Schlüsseldatei>                    legt den geheimen Schlüssel an und zeigt den öffentlichen
//!   sign sign <Schlüsseldatei> <Version> <Datei>    schreibt <Datei>.sig und prüft sie wie der Client beim Update
#[allow(dead_code)]
#[path = "../src/update.rs"]
mod update;

use anyhow::{Context, Result, bail};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::io::Write;

fn pair(pkcs8: &[u8]) -> Result<(Ed25519KeyPair, String)> {
    let p = Ed25519KeyPair::from_pkcs8(pkcs8).map_err(|e| anyhow::anyhow!("Schlüsseldatei ungültig: {e}"))?;
    let public = p.public_key().as_ref().iter().map(|b| format!("{b:02x}")).collect();
    Ok((p, public))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["keygen", file] => {
            let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| anyhow::anyhow!("kein Zufall verfügbar"))?;
            // create_new: Ein vorhandener Schlüssel wird nie überschrieben, sonst bekäme niemand mehr Updates
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(file).with_context(|| format!("{file} anlegen"))?;
            f.write_all(key.as_ref())?;
            println!("{}", pair(key.as_ref())?.1);
        }
        ["sign", key, version, file] => {
            let (p, public) = pair(&std::fs::read(key).with_context(|| format!("{key} lesen"))?)?;
            let data = std::fs::read(file).with_context(|| format!("{file} lesen"))?;
            let sig = p.sign(&update::message(version, &update::asset(), &data));
            let expected = update::setting("key").context("In client/update.conf fehlt der öffentliche Schlüssel.")?;
            update::verify(expected, version, &update::asset(), &data, sig.as_ref())
                .with_context(|| format!("Die Schlüsseldatei gehört zu {public}, im Programm steht {expected}."))?;
            std::fs::write(format!("{file}.sig"), sig.as_ref())?;
        }
        _ => bail!("sign keygen <Schlüsseldatei> | sign sign <Schlüsseldatei> <Version> <Datei>"),
    }
    Ok(())
}
