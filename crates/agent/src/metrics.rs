//! Pure parsers for what `sample` reads. Each returns `None` for input it does not understand:
//! an unknown metric, never a zero. They follow how the ServerAlyzer app reads the same files
//! over SSH, so the app and the agent show the same numbers. Percents are hundredths.

use sabuf::PERCENT_MAX;

/// Parses a run of ASCII digits, nothing else: no sign, no spaces.
fn digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `part / whole` in hundredths of a percent, rounded half up. `None` when `whole` is zero or
/// `part` is above it.
fn hundredths(part: u64, whole: u64) -> Option<u16> {
    if whole == 0 || part > whole {
        return None;
    }
    let (part, whole) = (u128::from(part), u128::from(whole));
    let value = (part * u128::from(PERCENT_MAX) + whole / 2) / whole;
    u16::try_from(value).ok()
}

/// The counters of the aggregate `cpu ` line of `/proc/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    /// user + nice + system + idle + iowait + irq + softirq + steal. guest and guest_nice are
    /// already counted in user and nice, so they are not added again.
    pub total: u64,
    /// idle + iowait.
    pub idle: u64,
}

/// Reads the aggregate `cpu ` line. `None` when it is missing, has fewer than 4 counters, has a
/// field that is not a number, or its sum overflows.
pub fn parse_stat(text: &str) -> Option<CpuTimes> {
    let line = text
        .lines()
        .find(|l| l.split_ascii_whitespace().next() == Some("cpu"))?;
    let values = line
        .split_ascii_whitespace()
        .skip(1)
        .map(digits)
        .collect::<Option<Vec<u64>>>()?;
    if values.len() < 4 {
        return None;
    }
    let total = values
        .iter()
        .take(8)
        .try_fold(0u64, |sum, &v| sum.checked_add(v))?;
    let idle = values
        .get(3)?
        .checked_add(values.get(4).copied().unwrap_or(0))?;
    Some(CpuTimes { total, idle })
}

/// CPU busy between two readings of `/proc/stat`. `None` when no time passed, a counter went
/// back, or idle grew more than the total.
pub fn cpu_percent(first: CpuTimes, second: CpuTimes) -> Option<u16> {
    let total = second.total.checked_sub(first.total)?;
    let idle = second.idle.checked_sub(first.idle)?;
    hundredths(total.checked_sub(idle)?, total)
}

/// Memory in use from `/proc/meminfo`: (MemTotal - MemAvailable) / MemTotal. Both lines are
/// required, in `kB`, with MemTotal above zero and MemAvailable not above it.
pub fn memory_percent(text: &str) -> Option<u16> {
    let mut total = None;
    let mut available = None;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let slot = match key.trim() {
            "MemTotal" => &mut total,
            "MemAvailable" => &mut available,
            _ => continue,
        };
        let mut tokens = rest.split_ascii_whitespace();
        if let (Some(value), Some("kB"), None) = (tokens.next(), tokens.next(), tokens.next())
            && let Some(kb) = digits(value).filter(|kb| kb.checked_mul(1024).is_some())
        {
            *slot = Some(kb);
        }
    }
    let (total, available) = (total?, available?);
    hundredths(total.checked_sub(available)?, total)
}

/// Disk of `/` in use from `statvfs`, as `df` counts it: used / (used + available to users),
/// where used = blocks - free. Blocks reserved for root count as neither, so a full disk reads
/// 100 %. Rounded up, like `df`.
pub fn disk_percent(blocks: u64, free: u64, available: u64) -> Option<u16> {
    let used = blocks.checked_sub(free)?;
    let whole = used.checked_add(available)?;
    if whole == 0 || available > free {
        return None;
    }
    let (part, whole) = (u128::from(used), u128::from(whole));
    let value = (part * u128::from(PERCENT_MAX)).div_ceil(whole);
    u16::try_from(value).ok()
}

/// The one-minute load average from `/proc/loadavg`, times 100. The kernel prints two decimals;
/// further digits, if any, are dropped.
pub fn load1(text: &str) -> Option<u32> {
    let field = text.split_ascii_whitespace().next()?;
    let (whole, frac) = field.split_once('.').unwrap_or((field, ""));
    let whole = u32::try_from(digits(whole)?).ok()?;
    let frac = if frac.is_empty() {
        0
    } else {
        let mut hundredths = 0u32;
        let mut scale = 10u32;
        for b in frac.bytes() {
            if !b.is_ascii_digit() {
                return None;
            }
            hundredths += u32::from(b - b'0') * scale;
            scale /= 10;
        }
        hundredths
    };
    whole.checked_mul(100)?.checked_add(frac)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT_A: &str = "cpu  100 0 50 800 50 0 0 0 7 7\ncpu0 100 0 50 800 50 0 0 0 0 0\n";
    const STAT_B: &str = "cpu  160 0 70 900 70 0 0 0 9 9\ncpu0 160 0 70 900 70 0 0 0 0 0\n";

    #[test]
    fn stat_sums_eight_fields_and_skips_per_cpu_lines() {
        let a = parse_stat(STAT_A).unwrap();
        assert_eq!(
            a,
            CpuTimes {
                total: 1000,
                idle: 850
            }
        );
        let late = parse_stat("intr 1\ncpu0 1 1 1 1\ncpu  1 2 3 4\n").unwrap();
        assert_eq!(late, CpuTimes { total: 10, idle: 4 });
    }

    #[test]
    fn stat_refuses_what_it_cannot_read() {
        assert_eq!(parse_stat(""), None);
        assert_eq!(parse_stat("cpu0 1 2 3 4 5\n"), None);
        assert_eq!(parse_stat("cpu  1 2 3\n"), None);
        assert_eq!(parse_stat("cpu  1 2 x 4 5\n"), None);
        assert_eq!(parse_stat("cpu  1 +2 3 4 5\n"), None);
        let max = u64::MAX;
        assert_eq!(parse_stat(&format!("cpu  {max} 1 0 0 0\n")), None);
    }

    #[test]
    fn cpu_percent_is_busy_over_total() {
        let (a, b) = (parse_stat(STAT_A).unwrap(), parse_stat(STAT_B).unwrap());
        // total delta 200, idle delta 120: 40 % busy.
        assert_eq!(cpu_percent(a, b), Some(4000));
        assert_eq!(cpu_percent(a, a), None);
        assert_eq!(cpu_percent(b, a), None);
        let idle_only = CpuTimes {
            total: 1100,
            idle: 950,
        };
        assert_eq!(cpu_percent(a, idle_only), Some(0));
        let bad = CpuTimes {
            total: 1010,
            idle: 900,
        };
        assert_eq!(cpu_percent(a, bad), None);
    }

    #[test]
    fn memory_is_total_minus_available() {
        let text = "MemTotal:       16000 kB\nMemFree:  1 kB\nMemAvailable:    4000 kB\n";
        assert_eq!(memory_percent(text), Some(7500));
        assert_eq!(
            memory_percent("MemTotal: 3 kB\nMemAvailable: 1 kB\n"),
            Some(6667)
        );
        assert_eq!(
            memory_percent("MemTotal: 10 kB\nMemAvailable: 10 kB\n"),
            Some(0)
        );
    }

    #[test]
    fn memory_refuses_what_it_cannot_read() {
        assert_eq!(memory_percent("MemTotal: 10 kB\n"), None);
        assert_eq!(memory_percent("MemTotal: 0 kB\nMemAvailable: 0 kB\n"), None);
        assert_eq!(
            memory_percent("MemTotal: 10 kB\nMemAvailable: 11 kB\n"),
            None
        );
        assert_eq!(
            memory_percent("MemTotal: 10 MB\nMemAvailable: 1 kB\n"),
            None
        );
        assert_eq!(memory_percent("MemTotal: 10\nMemAvailable: 1 kB\n"), None);
        let huge = u64::MAX / 512;
        assert_eq!(
            memory_percent(&format!("MemTotal: {huge} kB\nMemAvailable: 1 kB\n")),
            None
        );
    }

    #[test]
    fn disk_matches_df() {
        // 1000 blocks, 100 free of which 50 are reserved: 900 / 950, df says 95 %.
        assert_eq!(disk_percent(1000, 100, 50), Some(9474));
        // Only reserved blocks left: full for a user.
        assert_eq!(disk_percent(1000, 50, 0), Some(10_000));
        assert_eq!(disk_percent(1000, 1000, 1000), Some(0));
        assert_eq!(disk_percent(3, 2, 2), Some(3334));
    }

    #[test]
    fn disk_refuses_impossible_counts() {
        assert_eq!(disk_percent(0, 0, 0), None);
        assert_eq!(disk_percent(10, 11, 0), None);
        assert_eq!(disk_percent(10, 5, 6), None);
    }

    #[test]
    fn load1_is_times_100() {
        assert_eq!(load1("0.42 0.30 0.10 1/123 4567\n"), Some(42));
        assert_eq!(load1("12.05 1 1 1/1 1\n"), Some(1205));
        assert_eq!(load1("3.5"), Some(350));
        assert_eq!(load1("3.999"), Some(399));
        assert_eq!(load1("7"), Some(700));
        assert_eq!(load1(""), None);
        assert_eq!(load1("-1.00"), None);
        assert_eq!(load1("1.x0"), None);
        assert_eq!(load1("99999999.00"), None);
    }
}
