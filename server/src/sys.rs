//! Programme des Systems aufrufen. Argumente gehen immer einzeln hinüber, nie durch eine Shell.

use std::io::Write;
use std::process::{Command, Stdio};

pub fn run(program: &str, args: &[&str]) -> Result<String, String> {
    run_with(program, args, "")
}

pub fn run_with(program: &str, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        .stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    if let Some(mut i) = child.stdin.take() {
        i.write_all(input.as_bytes()).map_err(|e| format!("{program}: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if err.is_empty() { format!("{program} endete mit {}", out.status) } else { err })
}

pub fn installed(program: &str) -> bool {
    ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"].iter().any(|d| std::path::Path::new(d).join(program).is_file())
}

/// Installiert Pakete mit dem Paketverwalter der Distribution; Namen je für apt, dnf und pacman.
pub fn install(apt: &[&str], dnf: &[&str], pacman: &[&str]) -> Result<(), String> {
    // außerhalb der Sperren des Agents, denn Pakete brauchen Netz und dürfen überall hin schreiben
    let base = ["--quiet", "--pipe", "--wait", "--collect", "--setenv=DEBIAN_FRONTEND=noninteractive", "--"];
    let call = |cmd: &[&str]| run("systemd-run", &[&base[..], cmd].concat()).map(drop);
    if installed("apt-get") {
        call(&["apt-get", "update", "-q"])?;
        call(&[&["apt-get", "install", "-yq", "--no-install-recommends"], apt].concat())
    } else if installed("dnf") {
        call(&[&["dnf", "install", "-y"], dnf].concat())
    } else if installed("pacman") {
        call(&[&["pacman", "-Sy", "--noconfirm", "--needed"], pacman].concat())
    } else {
        Err("Kein bekannter Paketverwalter (apt, dnf, pacman) gefunden.".into())
    }
}
