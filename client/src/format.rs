//! Zahlen für die Anzeige, in der Schreibweise der gewählten Sprache.

use crate::lang::english;
use crate::tf;

pub fn dec(v: f64, digits: usize) -> String {
    let s = format!("{v:.digits$}");
    if english() { s } else { s.replace('.', ",") }
}

pub fn pct(v: f32) -> String {
    format!("{} %", dec(f64::from(v), 1))
}

pub fn bytes(b: u64) -> String {
    let b = b as f64;
    const K: f64 = 1024.0;
    if b < K {
        format!("{} B", dec(b, 0))
    } else if b >= K * K * K * K {
        format!("{} TB", dec(b / K / K / K / K, 2))
    } else if b >= K * K * K {
        format!("{} GB", dec(b / K / K / K, 1))
    } else if b >= K * K {
        format!("{} MB", dec(b / K / K, 0))
    } else {
        format!("{} KB", dec(b / K, 0))
    }
}

pub fn rate(bps: f64) -> String {
    if bps >= 1e6 { format!("{} MB/s", dec(bps / 1e6, 1)) } else { format!("{} KB/s", dec(bps / 1e3, 0)) }
}

pub fn uptime(s: u64) -> String {
    let (d, h, m) = (s / 86400, s % 86400 / 3600, s % 3600 / 60);
    if d > 0 { tf!("{} T {} Std", d, h) } else if h > 0 { tf!("{} Std {} Min", h, m) } else { tf!("{} Min", m) }
}

/// Sekunden seit 1970 in Ortszeit, z. B. „24.12.2026 18:05“
pub fn time(secs: i64) -> String {
    use chrono::{Local, TimeZone};
    if secs <= 0 {
        return String::new();
    }
    Local.timestamp_opt(secs, 0).single().map_or(String::new(), |t| t.format(if english() { "%Y-%m-%d %H:%M" } else { "%d.%m.%Y %H:%M" }).to_string())
}

/// Zugriffsrechte wie bei `ls`
pub fn mode(m: u32) -> String {
    (0..9).map(|i| if m >> (8 - i) & 1 == 1 { ['r', 'w', 'x'][i % 3] } else { '-' }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn german_numbers() {
        assert_eq!(pct(12.34), "12,3 %");
        assert_eq!(bytes(1536 * 1024 * 1024), "1,5 GB");
        assert_eq!(bytes(5 * 1024 * 1024), "5 MB");
        assert_eq!(bytes(4099 * 1024 * 1024 * 1024), "4,00 TB");
        assert_eq!((bytes(12), mode(0o754)), ("12 B".into(), "rwxr-xr--".into()));
        assert_eq!(rate(2_500_000.0), "2,5 MB/s");
        assert_eq!(uptime(90_000), "1 T 1 Std");
    }
}
