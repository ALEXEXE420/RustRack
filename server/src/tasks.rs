//! Prozesse auslesen und beenden.

use rustrack_shared::proc::parse_stat;
use rustrack_shared::rights::Rights;
use rustrack_shared::{Raw, RawProc, SignalKind};
use std::collections::HashMap;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;

fn read(path: &str) -> String {
    fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

/// uid → Name aus /etc/passwd
pub fn users() -> HashMap<u32, String> {
    read("/etc/passwd")
        .lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            Some((f.nth(1)?.parse().ok()?, name.to_string()))
        })
        .collect()
}

pub fn collect() -> Raw {
    let users = users();
    let mut procs = Vec::new();
    for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        // Prozesse dürfen mitten im Lesen enden: dann fehlen sie einfach
        let stat = read(&format!("/proc/{pid}/stat"));
        let Ok(meta) = e.metadata() else { continue };
        if stat.is_empty() {
            continue;
        }
        let command = read(&format!("/proc/{pid}/cmdline")).split('\0').filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        let user = users.get(&meta.uid()).cloned().unwrap_or_else(|| meta.uid().to_string());
        procs.push(RawProc { stat, user, command: command.chars().take(512).collect() });
    }
    Raw {
        stat: read("/proc/stat"),
        meminfo: read("/proc/meminfo"),
        netdev: read("/proc/net/dev"),
        loadavg: read("/proc/loadavg"),
        uptime: read("/proc/uptime"),
        page_size: unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64,
        procs,
    }
}

/// Beendet einen Prozess. Prozesse von root sind dem Admin vorbehalten.
pub fn signal(rights: &Rights, pid: u32, start: u64, kind: SignalKind) -> Result<(), String> {
    if !rights.kill {
        return Err("Keine Berechtigung, Prozesse zu beenden.".into());
    }
    if pid <= 1 || pid == std::process::id() {
        return Err("Dieser Prozess ist geschützt.".into());
    }
    // Erst den Prozess festhalten (pidfd), dann prüfen: Danach kann die PID nicht mehr unbemerkt an einen anderen gehen.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(format!("Prozess {pid} nicht erreichbar: {}", std::io::Error::last_os_error()));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let now = parse_stat(&read(&format!("/proc/{pid}/stat"))).ok_or("Den Prozess gibt es nicht mehr.")?;
    if now.start != start {
        return Err("Unter dieser PID läuft inzwischen ein anderer Prozess.".into());
    }
    let owner = fs::metadata(format!("/proc/{pid}")).map_err(|e| e.to_string())?.uid();
    if owner == 0 && !rights.accounts {
        return Err("Keine Berechtigung: Der Prozess gehört root.".into());
    }
    let sig = match kind {
        SignalKind::Terminate => libc::SIGTERM,
        SignalKind::Kill => libc::SIGKILL,
    };
    let r = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), sig, std::ptr::null::<libc::siginfo_t>(), 0) };
    if r < 0 { Err(std::io::Error::last_os_error().to_string()) } else { Ok(()) }
}

/// Trennt die SSH-Sitzungen eines Users (der Teil von sshd, der als er läuft) oder beendet alle seine Prozesse.
pub fn end_processes(uid: u32, only_ssh: bool) {
    let of_user = || {
        fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(move |e| {
            let pid = e.file_name().to_str()?.parse::<i32>().ok()?;
            let ssh = || read(&format!("/proc/{pid}/comm")).starts_with("sshd");
            (e.metadata().ok()?.uid() == uid && (!only_ssh || ssh())).then_some(pid)
        })
    };
    for _ in 0..20 {
        let pids: Vec<i32> = of_user().collect();
        if pids.is_empty() {
            return;
        }
        for pid in pids {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
