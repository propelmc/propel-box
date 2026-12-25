//! The values flags take: durations (`--timeout 30s`, `--wait-capacity 2m`, `--max-age 1d12h`)
//! and memory sizes (`--mem 4G`), plus their display; and points in time ([`rfc3339`]).
//!
//! A **duration** is one or more `<integer><unit>` parts in descending order, units `d`, `h`,
//! `m`, `s`, `ms` (the recipe's own syntax, `docs/recipe.md` "Durations"), or a bare integer of
//! seconds. A **size** is MiB: a bare integer, or `<integer>` with `M`/`MiB`/`MB` or
//! `G`/`GiB`/`GB` (any case; binary units either way, as the recipe's `java.heap`): `--mem`
//! ([`parse_mib`], above 0). `PROPEL_BOX_CACHE_MAX` ([`parse_bytes`]) also takes `T`/`TiB`/`TB`,
//! and 0.

use crate::error::{Error, Result};
use std::time::Duration;

/// `s` as a duration.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let bad = || {
        Error::invalid(format!(
            "{s:?} is not a duration (e.g. 30s, 2m, 1h30m, 500ms; a bare number is seconds)"
        ))
    };
    let t = s.trim();
    if t.is_empty() {
        return Err(bad());
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return t.parse::<u64>().map(Duration::from_secs).map_err(|_| bad());
    }
    const UNITS: [(&str, u64); 5] = [
        ("d", 86_400_000),
        ("h", 3_600_000),
        ("m", 60_000),
        ("s", 1000),
        ("ms", 1),
    ];
    let mut rest = t;
    let mut total: u64 = 0;
    let mut last = usize::MAX;
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return Err(bad());
        }
        let n: u64 = rest[..digits].parse().map_err(|_| bad())?;
        rest = &rest[digits..];
        let unit_len = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        let unit = &rest[..unit_len];
        rest = &rest[unit_len..];
        let i = UNITS.iter().position(|(u, _)| *u == unit).ok_or_else(bad)?;
        if last != usize::MAX && i <= last {
            return Err(bad());
        }
        last = i;
        total = n
            .checked_mul(UNITS[i].1)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(bad)?;
    }
    Ok(Duration::from_millis(total))
}

/// Size units (any case), in MiB.
const UNITS: &[(&str, u64)] = &[
    ("", 1),
    ("m", 1),
    ("mb", 1),
    ("mib", 1),
    ("g", GIB),
    ("gb", GIB),
    ("gib", GIB),
    ("t", TIB),
    ("tb", TIB),
    ("tib", TIB),
];
const GIB: u64 = 1 << 10;
const TIB: u64 = 1 << 20;

/// `s` in MiB: an integer and a unit no larger than `largest` MiB; `None` when it isn't one.
fn size_mib(s: &str, largest: u64) -> Option<u64> {
    let t = s.trim();
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let n: u64 = t[..digits].parse().ok()?;
    let unit = t[digits..].to_ascii_lowercase();
    let (_, factor) = UNITS.iter().find(|(u, f)| *u == unit && *f <= largest)?;
    n.checked_mul(*factor)
}

/// `s` as MiB.
pub fn parse_mib(s: &str) -> Result<u32> {
    size_mib(s, GIB)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| Error::invalid(format!("{s:?} is not a memory size (e.g. 2048, 2048M, 4G)")))
}

/// `s` as bytes; `0` is fine.
pub fn parse_bytes(s: &str) -> Result<u64> {
    size_mib(s, TIB)
        .and_then(|v| v.checked_mul(1 << 20))
        .ok_or_else(|| Error::invalid(format!("{s:?} is not a size (e.g. 10GiB, 512M, 0)")))
}

/// `d` for people: `350ms`, `2.1s`, `3m05s`, `2h10m`, `1d4h`.
pub fn human_duration(d: Duration) -> String {
    let ms = d.as_millis();
    let s = d.as_secs();
    if ms < 1000 {
        format!("{ms}ms")
    } else if s < 60 {
        format!("{:.1}s", d.as_secs_f64())
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else if s < 86_400 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d{}h", s / 86_400, (s % 86_400) / 3600)
    }
}

/// An age or uptime for people, in whole seconds: `0s`, `42s`, then as [`human_duration`].
pub fn human_age(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..60 => format!("{s}s"),
        _ => human_duration(d),
    }
}

/// `n` bytes for people: `512 B`, `12.0 MiB`, `1.5 GiB`.
pub fn human_bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    let f = n as f64;
    if f < KIB {
        format!("{n} B")
    } else if f < KIB * KIB {
        format!("{:.1} KiB", f / KIB)
    } else if f < KIB * KIB * KIB {
        format!("{:.1} MiB", f / (KIB * KIB))
    } else {
        format!("{:.1} GiB", f / (KIB * KIB * KIB))
    }
}

/// `d` in whole milliseconds, saturating.
pub fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// `t`'s civil UTC time: `(year, month, day, weekday (0 Sunday), seconds of the day)`.
pub fn civil(t: std::time::SystemTime) -> (i64, i64, i64, i64, i64) {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
    let days = secs.div_euclid(86_400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, day, (days + 4).rem_euclid(7), secs.rem_euclid(86_400))
}

/// `t` as the runtime writes a time: RFC 3339 UTC with nanoseconds.
pub fn rfc3339(t: std::time::SystemTime) -> String {
    let (y, m, day, _, sod) = civil(t);
    let nanos = t
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    format!(
        "{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}.{nanos:09}Z",
        sod / 3600,
        sod % 3600 / 60,
        sod % 60,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_whole_seconds() {
        let age = |s| human_age(Duration::from_secs(s));
        assert_eq!([age(0), age(42), age(185)], ["0s", "42s", "3m05s"]);
    }

    #[test]
    fn durations() {
        let ms = |s: &str| parse_duration(s).map(|d| d.as_millis());
        assert_eq!(ms("30").unwrap(), 30_000);
        assert_eq!(ms("250ms").unwrap(), 250);
        assert_eq!(ms("1m30s").unwrap(), 90_000);
        assert_eq!(ms(" 2h ").unwrap(), 7_200_000);
        assert_eq!(ms("1d2h3m4s5ms").unwrap(), 93_784_005);
        assert_eq!(ms("0s").unwrap(), 0);
        for bad in [
            "",
            "s",
            "1.5s",
            "-1s",
            "1s1m",
            "1s1s",
            "10x",
            "99999999999999999999",
            "99999999999999999d",
        ] {
            let e = parse_duration(bad).unwrap_err();
            assert_eq!(e.code, "invalid_argument", "{bad}");
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_mib("2048").unwrap(), 2048);
        assert_eq!(parse_mib("1536M").unwrap(), 1536);
        assert_eq!(parse_mib("4G").unwrap(), 4096);
        assert_eq!(parse_mib("4gib").unwrap(), 4096);
        assert_eq!(parse_mib("2GB").unwrap(), 2048);
        for bad in ["", "G", "4P", "0", "9999999G", "1.5G", "4T"] {
            assert!(parse_mib(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_bytes("10GiB").unwrap(), 10 << 30);
        assert_eq!(parse_bytes("512").unwrap(), 512 << 20);
        assert_eq!(parse_bytes("2t").unwrap(), 2 << 40);
        assert_eq!(parse_bytes("0").unwrap(), 0);
        for bad in ["", "-1", "1.5G", "lots", "99999999999999T"] {
            assert_eq!(parse_bytes(bad).unwrap_err().code, "invalid_argument", "{bad}");
        }
    }

    #[test]
    fn displays() {
        assert_eq!(human_duration(Duration::from_millis(350)), "350ms");
        assert_eq!(human_duration(Duration::from_millis(2100)), "2.1s");
        assert_eq!(human_duration(Duration::from_secs(185)), "3m05s");
        assert_eq!(human_duration(Duration::from_secs(7800)), "2h10m");
        assert_eq!(human_duration(Duration::from_secs(100_800)), "1d4h");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KiB");
        assert_eq!(human_bytes(12 << 20), "12.0 MiB");
        assert_eq!(human_bytes(3 << 29), "1.5 GiB");
        assert_eq!(millis(Duration::from_secs(2)), 2000);
    }
}
