//! Auswertung von /proc. Der Agent liest die Dateien selbst; ohne Agent liefert ein Shell-Befehl über SSH denselben Text
//! ([`SHELL_DUMP`]). Beide Wege enden in [`Raw`] und laufen durch denselben [`Sampler`].

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub user: String,
    pub command: String,
    pub state: char,
    /// Anteil an der gesamten CPU (alle Kerne = 100 %)
    pub cpu_pct: f32,
    pub mem_bytes: u64,
    pub threads: u32,
    /// Startzeit in Ticks seit dem Hochfahren; mit der PID zusammen eindeutig
    pub start: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub cpu_pct: f32,
    pub cores_pct: Vec<f32>,
    pub mem_total: u64,
    pub mem_used: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub net_down_bps: f64,
    pub net_up_bps: f64,
    pub load: [f32; 3],
    pub uptime_s: u64,
    pub procs: Vec<Proc>,
}

#[derive(Debug, Clone, Default)]
pub struct RawProc {
    /// Zeile aus /proc/<pid>/stat
    pub stat: String,
    pub user: String,
    pub command: String,
}

#[derive(Debug, Clone, Default)]
pub struct Raw {
    pub stat: String,
    pub meminfo: String,
    pub netdev: String,
    pub loadavg: String,
    pub uptime: String,
    pub page_size: u64,
    pub procs: Vec<RawProc>,
}

/// Gibt einen kompletten Stand als Text aus. Nur Programme, die auf jedem Server da sind (cat, ps, getconf).
/// Prozesse, die währenddessen enden, erzeugen Fehlermeldungen von cat; die sind hier ohne Bedeutung.
pub const SHELL_DUMP: &str = "export LC_ALL=C; echo @@page; getconf PAGESIZE; echo @@stat; cat /proc/stat; echo @@meminfo; cat /proc/meminfo; \
echo @@netdev; cat /proc/net/dev; echo @@loadavg; cat /proc/loadavg; echo @@uptime; cat /proc/uptime; \
echo @@ps; ps -eo pid=,user:32=,args= -ww; echo @@procs; cat /proc/[0-9]*/stat 2>/dev/null; echo @@end";

impl Raw {
    /// Liest die Ausgabe von [`SHELL_DUMP`]. `None`, wenn sie unvollständig ist.
    pub fn from_dump(text: &str) -> Option<Raw> {
        const SECTIONS: [&str; 9] = ["page", "stat", "meminfo", "netdev", "loadavg", "uptime", "ps", "procs", "end"];
        let mut parts: HashMap<&str, Vec<&str>> = HashMap::new();
        // Die Abschnitte kommen in fester Reihenfolge: Ein Prozess, der „@@end“ im Namen trägt, kann so nichts verschieben.
        let mut next = 0;
        for line in text.lines() {
            if next < SECTIONS.len() && line.strip_prefix("@@") == Some(SECTIONS[next]) {
                next += 1;
            } else if next > 0 {
                parts.entry(SECTIONS[next - 1]).or_default().push(line);
            }
        }
        if next != SECTIONS.len() {
            return None;
        }
        let mut join = |k: &str| parts.remove(k).unwrap_or_default().join("\n");
        let page_size = join("page").trim().parse().unwrap_or(4096);
        let ps = join("ps");
        let mut who: HashMap<u32, (String, String)> = HashMap::new();
        for l in ps.lines() {
            let l = l.trim_start();
            let Some((pid, rest)) = l.split_once(char::is_whitespace) else { continue };
            let Ok(pid) = pid.parse() else { continue };
            let rest = rest.trim_start();
            let (user, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            who.insert(pid, (user.to_string(), args.trim().to_string()));
        }
        let procs = join("procs")
            .lines()
            .filter_map(|l| {
                let pid: u32 = l.split_once(' ')?.0.parse().ok()?;
                let (user, command) = who.remove(&pid).unwrap_or_default();
                Some(RawProc { stat: l.to_string(), user, command })
            })
            .collect();
        Some(Raw {
            stat: join("stat"),
            meminfo: join("meminfo"),
            netdev: join("netdev"),
            loadavg: join("loadavg"),
            uptime: join("uptime"),
            page_size,
            procs,
        })
    }
}

/// Felder aus /proc/<pid>/stat.
#[derive(Debug, PartialEq)]
pub struct Stat {
    pub pid: u32,
    pub name: String,
    pub state: char,
    pub ppid: u32,
    pub ticks: u64,
    pub threads: u32,
    pub start: u64,
    pub rss_pages: u64,
}

/// Der Name steht in Klammern und darf selbst Leerzeichen und Klammern enthalten, deshalb zählt die letzte „)“.
pub fn parse_stat(line: &str) -> Option<Stat> {
    let (open, close) = (line.find('(')?, line.rfind(')')?);
    let pid = line[..open].trim().parse().ok()?;
    let name = line.get(open + 1..close)?.to_string();
    let f: Vec<&str> = line[close + 1..].split_whitespace().collect();
    let n = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok());
    Some(Stat {
        pid,
        name,
        state: f.first()?.chars().next()?,
        ppid: n(1)? as u32,
        ticks: n(11)? + n(12)?,
        threads: n(17)? as u32,
        start: n(19)?,
        rss_pages: n(21).unwrap_or(0),
    })
}

/// (Name, aktiv, gesamt) je CPU-Zeile aus /proc/stat
fn cpu_lines(stat: &str) -> Vec<(u64, u64)> {
    stat.lines()
        .take_while(|l| l.starts_with("cpu"))
        .map(|l| {
            // guest und guest_nice stecken schon in user und nice
            let v: Vec<u64> = l.split_whitespace().skip(1).take(8).filter_map(|x| x.parse().ok()).collect();
            let total: u64 = v.iter().sum();
            let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
            (total - idle, total)
        })
        .collect()
}

fn meminfo(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':')?.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0)
        * 1024
}

/// Empfangene und gesendete Bytes der echten Adapter (ohne lo und die Brücken und Paare von Containern, die denselben
/// Verkehr ein zweites Mal zählen würden).
fn net_total(text: &str) -> (u64, u64) {
    let mut sum = (0, 0);
    for l in text.lines() {
        let Some((name, rest)) = l.split_once(':') else { continue };
        let name = name.trim();
        if name == "lo" || ["veth", "docker", "br-", "virbr", "tun", "tap", "wg"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        sum.0 += v.first().copied().unwrap_or(0);
        sum.1 += v.get(8).copied().unwrap_or(0);
    }
    sum
}

fn pct(active: u64, total: u64) -> f32 {
    if total == 0 { 0.0 } else { (active as f32 / total as f32 * 100.0).clamp(0.0, 100.0) }
}

/// Macht aus zwei aufeinanderfolgenden Ständen Prozentwerte und Raten. Beim ersten Stand sind sie 0.
#[derive(Default)]
pub struct Sampler {
    cpus: Vec<(u64, u64)>,
    net: Option<(u64, u64, f64)>,
    ticks: HashMap<(u32, u64), u64>,
}

impl Sampler {
    pub fn sample(&mut self, raw: &Raw) -> Snapshot {
        let cpus = cpu_lines(&raw.stat);
        let delta = |i: usize| -> (u64, u64) {
            match (self.cpus.get(i), cpus.get(i)) {
                (Some(a), Some(b)) => (b.0.saturating_sub(a.0), b.1.saturating_sub(a.1)),
                _ => (0, 0),
            }
        };
        let all = delta(0);
        let cores_pct = (1..cpus.len()).map(delta).map(|(a, t)| pct(a, t)).collect();

        let uptime: f64 = raw.uptime.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let net = net_total(&raw.netdev);
        let (mut down, mut up) = (0.0, 0.0);
        if let Some((d, u, t)) = self.net {
            let secs = uptime - t;
            if secs > 0.0 {
                down = net.0.saturating_sub(d) as f64 / secs;
                up = net.1.saturating_sub(u) as f64 / secs;
            }
        }

        let first = self.cpus.is_empty();
        let mut ticks = HashMap::with_capacity(raw.procs.len());
        let procs = raw
            .procs
            .iter()
            .filter_map(|r| {
                let s = parse_stat(&r.stat)?;
                let key = (s.pid, s.start);
                ticks.insert(key, s.ticks);
                // neuer Prozess: alles, was er bisher gerechnet hat, fiel in diesen Zeitraum
                let before = self.ticks.get(&key).copied().unwrap_or(if first { s.ticks } else { 0 });
                Some(Proc {
                    pid: s.pid,
                    ppid: s.ppid,
                    cpu_pct: pct(s.ticks.saturating_sub(before), all.1),
                    mem_bytes: s.rss_pages * raw.page_size,
                    threads: s.threads,
                    start: s.start,
                    state: s.state,
                    name: s.name,
                    user: r.user.clone(),
                    command: r.command.clone(),
                })
            })
            .collect();

        self.cpus = cpus;
        self.net = Some((net.0, net.1, uptime));
        self.ticks = ticks;

        let total = meminfo(&raw.meminfo, "MemTotal");
        let swap = meminfo(&raw.meminfo, "SwapTotal");
        let mut load = [0.0; 3];
        for (l, v) in load.iter_mut().zip(raw.loadavg.split_whitespace()) {
            *l = v.parse().unwrap_or(0.0);
        }
        Snapshot {
            cpu_pct: pct(all.0, all.1),
            cores_pct,
            mem_total: total,
            mem_used: total.saturating_sub(meminfo(&raw.meminfo, "MemAvailable")),
            swap_total: swap,
            swap_used: swap.saturating_sub(meminfo(&raw.meminfo, "SwapFree")),
            net_down_bps: down,
            net_up_bps: up,
            load,
            uptime_s: uptime as u64,
            procs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat_line(pid: u32, name: &str, ticks: u64, start: u64) -> String {
        format!("{pid} ({name}) S 1 1 1 0 -1 4194304 100 0 0 0 {ticks} 0 0 0 20 0 3 0 {start} 1000000 250 18446744073709551615")
    }

    fn dump(busy: u64, ticks: u64, up: f64, rx: u64) -> String {
        format!(
            "@@page\n4096\n@@stat\ncpu  {busy} 0 0 1000 0 0 0 0 0 0\ncpu0 {busy} 0 0 1000 0 0 0 0 0 0\nintr 5\n@@meminfo\nMemTotal: 1000 kB\nMemAvailable: 400 kB\nSwapTotal: 0 kB\n\
             @@netdev\nInter-| Receive\n  lo: 999 0 0 0 0 0 0 0 999 0\neth0:{rx} 0 0 0 0 0 0 0 50 0\n@@loadavg\n0.50 0.25 0.10 1/2 3\n@@uptime\n{up} 1\n\
             @@ps\n   42 steam            /opt/my server --x\n@@procs\n{}\n@@end\n",
            stat_line(42, "my) (srv", ticks, 7)
        )
    }

    #[test]
    fn names_with_spaces_and_brackets() {
        let s = parse_stat(&stat_line(9, "a) S (b c", 12, 77)).unwrap();
        assert_eq!((s.pid, s.name.as_str(), s.ppid, s.ticks, s.threads, s.start, s.rss_pages), (9, "a) S (b c", 1, 12, 3, 77, 250));
        assert!(parse_stat("kaputt").is_none());
    }

    #[test]
    fn two_dumps_give_rates() {
        let mut s = Sampler::default();
        let first = s.sample(&Raw::from_dump(&dump(0, 500, 10.0, 1000)).unwrap());
        assert_eq!(first.cpu_pct, 0.0);
        assert_eq!(first.procs[0].cpu_pct, 0.0, "die Rechenzeit vor dem Verbinden zählt nicht");
        let b = s.sample(&Raw::from_dump(&dump(100, 550, 12.0, 5000)).unwrap());
        assert_eq!(b.cpu_pct, 100.0);
        assert_eq!(b.procs[0].cpu_pct, 50.0);
        assert_eq!(b.net_down_bps, 2000.0);
        assert_eq!((b.mem_total, b.mem_used), (1000 * 1024, 600 * 1024));
        assert_eq!((b.procs[0].user.as_str(), b.procs[0].command.as_str()), ("steam", "/opt/my server --x"));
        assert_eq!(b.procs[0].mem_bytes, 250 * 4096);
    }

    #[test]
    fn a_reused_pid_is_a_new_process() {
        let mut s = Sampler::default();
        let mk = |t, start| Raw { stat: format!("cpu {t} 0 0 0"), procs: vec![RawProc { stat: stat_line(5, "x", t, start), ..Default::default() }], ..Default::default() };
        s.sample(&mk(1000, 1));
        let b = s.sample(&mk(1100, 2));
        assert_eq!(b.procs[0].cpu_pct, 100.0);
    }

    #[test]
    fn a_cut_off_dump_is_refused() {
        let d = dump(0, 0, 1.0, 0);
        assert!(Raw::from_dump(&d[..d.len() - 8]).is_none());
        assert!(Raw::from_dump("bash: ps: not found").is_none());
    }
}
