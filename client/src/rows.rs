//! Zeilen der Taskansicht: gruppieren, suchen, sortieren. Das Gruppieren folgt TaskPulse: Ein Prozess gehört zu seinem
//! obersten Vorfahren mit gleichem Namen.

use rustrack_shared::Proc;
use std::collections::{HashMap, HashSet};

/// PID und Startzeit: bleibt eindeutig, auch wenn eine PID neu vergeben wird.
pub type Key = (u32, u64);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sort {
    Name,
    Pid,
    User,
    Cpu,
    Mem,
    Threads,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub key: Key,
    pub name: String,
    pub user: String,
    pub command: String,
    pub cpu: f32,
    pub mem: u64,
    pub threads: u32,
    /// Alle Prozesse dieser Zeile (bei einer Gruppe mehrere)
    pub members: Vec<Key>,
    pub child: bool,
    pub expanded: bool,
}

fn single(p: &Proc, child: bool) -> Row {
    Row {
        key: (p.pid, p.start),
        name: p.name.clone(),
        user: p.user.clone(),
        command: p.command.clone(),
        cpu: p.cpu_pct,
        mem: p.mem_bytes,
        threads: p.threads,
        members: vec![(p.pid, p.start)],
        child,
        expanded: false,
    }
}

fn sort_rows(rows: &mut [Row], sort: Sort, desc: bool) {
    rows.sort_by(|a, b| {
        let o = match sort {
            Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            Sort::Pid => a.key.0.cmp(&b.key.0),
            Sort::User => a.user.cmp(&b.user),
            Sort::Cpu => a.cpu.total_cmp(&b.cpu),
            Sort::Mem => a.mem.cmp(&b.mem),
            Sort::Threads => a.threads.cmp(&b.threads),
        };
        // bei Gleichstand feste Reihenfolge, damit Zeilen nicht springen
        (if desc { o.reverse() } else { o }).then(a.key.cmp(&b.key))
    });
}

pub fn build(procs: &[Proc], search: &str, group: bool, expanded: &HashSet<Key>, sort: Sort, desc: bool) -> Vec<Row> {
    let needle = search.trim().to_lowercase();
    let hit = |p: &Proc| {
        needle.is_empty()
            || p.name.to_lowercase().contains(&needle)
            || p.command.to_lowercase().contains(&needle)
            || p.user.to_lowercase().contains(&needle)
            || p.pid.to_string() == needle
    };
    if !group {
        let mut rows: Vec<Row> = procs.iter().filter(|p| hit(p)).map(|p| single(p, false)).collect();
        sort_rows(&mut rows, sort, desc);
        return rows;
    }
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let root = |p: &Proc| {
        let mut cur = p;
        for _ in 0..64 {
            match by_pid.get(&cur.ppid) {
                Some(up) if up.pid != cur.pid && up.start <= cur.start && up.name == cur.name => cur = up,
                _ => break,
            }
        }
        cur.pid
    };
    let mut groups: HashMap<u32, Vec<Row>> = HashMap::new();
    for p in procs.iter().filter(|p| hit(p)) {
        groups.entry(root(p)).or_default().push(single(p, true));
    }
    let mut children: HashMap<Key, Vec<Row>> = HashMap::new();
    let mut tops: Vec<Row> = groups
        .into_iter()
        .map(|(pid, mut members)| {
            // Trifft die Suche nur Kinder, steht das älteste davon für die Gruppe
            let head = members.iter().position(|m| m.key.0 == pid).unwrap_or_else(|| {
                (0..members.len()).min_by_key(|&i| members[i].key.1).unwrap_or(0)
            });
            let mut top = Row { child: false, ..members[head].clone() };
            if members.len() > 1 {
                top.cpu = members.iter().map(|m| m.cpu).sum();
                top.mem = members.iter().map(|m| m.mem).sum();
                top.threads = members.iter().map(|m| m.threads).sum();
                top.members = members.iter().map(|m| m.key).collect();
                top.expanded = expanded.contains(&top.key);
                if top.expanded {
                    sort_rows(&mut members, sort, desc);
                    children.insert(top.key, members);
                }
            }
            top
        })
        .collect();
    sort_rows(&mut tops, sort, desc);
    let mut out = Vec::with_capacity(tops.len());
    for t in tops {
        let kids = children.remove(&t.key);
        out.push(t);
        out.extend(kids.into_iter().flatten());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, ppid: u32, name: &str, cpu: f32) -> Proc {
        Proc { pid, ppid, name: name.into(), cpu_pct: cpu, mem_bytes: 100, threads: 1, start: u64::from(pid), ..Default::default() }
    }

    #[test]
    fn same_named_children_join_their_parent() {
        let procs = [p(1, 0, "systemd", 0.0), p(10, 1, "nginx", 1.0), p(11, 10, "nginx", 5.0), p(12, 10, "sh", 2.0)];
        let rows = build(&procs, "", true, &HashSet::new(), Sort::Cpu, true);
        assert_eq!(rows.iter().map(|r| (r.name.as_str(), r.members.len())).collect::<Vec<_>>(), [("nginx", 2), ("sh", 1), ("systemd", 1)]);
        assert_eq!((rows[0].cpu, rows[0].mem, rows[0].key.0), (6.0, 200, 10));
        let open = build(&procs, "", true, &HashSet::from([(10, 10)]), Sort::Cpu, true);
        assert_eq!(open.iter().map(|r| (r.key.0, r.child)).collect::<Vec<_>>(), [(10, false), (11, true), (10, true), (12, false), (1, false)]);
    }

    #[test]
    fn search_and_sort() {
        let procs = [p(5, 1, "Beta", 0.0), p(6, 1, "alpha", 0.0), p(7, 1, "gamma", 0.0)];
        let rows = build(&procs, "", false, &HashSet::new(), Sort::Name, false);
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["alpha", "Beta", "gamma"]);
        assert_eq!(build(&procs, "BET", true, &HashSet::new(), Sort::Cpu, true).len(), 1);
        assert_eq!(build(&procs, "7", true, &HashSet::new(), Sort::Cpu, true)[0].key.0, 7);
    }
}
