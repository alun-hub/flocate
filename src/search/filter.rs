//! Filters on when a file was changed and how large it is, and the order of the results.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::output::{format_bytes, format_timestamp_local};

const NS: i64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortOrder {
    /// The best match first.
    #[default]
    Best,
    /// The most recently changed first.
    Changed,
    /// The largest first.
    Size,
}

impl SortOrder {
    pub const ALL: &'static [Self] = &[Self::Best, Self::Changed, Self::Size];

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "best" | "match" => Some(Self::Best),
            "changed" | "time" => Some(Self::Changed),
            "size" => Some(Self::Size),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Best => "Best match",
            Self::Changed => "Last changed",
            Self::Size => "Largest",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Best => Self::Changed,
            Self::Changed => Self::Size,
            Self::Size => Self::Best,
        }
    }
}

/// What is shown next to each result, because the query is about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detail {
    Changed,
    Size,
}

impl Detail {
    /// `value` is the one of a `SearchHit`: negative if there is nothing to show.
    pub fn format(self, value: i64) -> String {
        match self {
            Self::Changed => format_timestamp_local(value.div_euclid(NS)),
            Self::Size => u64::try_from(value).map(format_bytes).unwrap_or_default(),
        }
    }

    /// Number of characters that all values fit in.
    pub const fn width(self) -> usize {
        match self {
            Self::Changed => 16,
            Self::Size => 11,
        }
    }
}

/// Values from `min` to `max`, both included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub min: i64,
    pub max: i64,
}

impl Range {
    const ALL: Self = Self {
        min: i64::MIN,
        max: i64::MAX,
    };

    pub fn contains(&self, value: i64) -> bool {
        (self.min..=self.max).contains(&value)
    }

    fn and(self, other: Self) -> Self {
        Self {
            min: self.min.max(other.min),
            max: self.max.min(other.max),
        }
    }
}

/// The filters `changed:` and `size:`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileFilter {
    /// Time of the last change in nanoseconds since 1970.
    pub changed: Option<Range>,
    /// Size in bytes. Directories have no size.
    pub size: Option<Range>,
}

impl FileFilter {
    pub fn is_empty(&self) -> bool {
        self.changed.is_none() && self.size.is_none()
    }

    /// Add `token` if it is a filter such as `changed:7d`. Returns `None` if it is an ordinary word, and
    /// an error if the value of the filter cannot be understood.
    pub fn add_token(&mut self, token: &str) -> Option<Result<(), String>> {
        let (name, value) = token.split_once(':')?;
        match name.to_ascii_lowercase().as_str() {
            "changed" => Some(self.add_changed(value)),
            "size" => Some(self.add_size(value)),
            _ => None,
        }
    }

    pub fn add_changed(&mut self, value: &str) -> Result<(), String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let range = parse_changed(value, now).ok_or_else(|| {
            format!(
                "Cannot understand changed:{value}. Examples: changed:7d (the last 7 days), changed:today, \
                 changed:2026-12-01, changed:2026-12-01..2026-12-24, changed:..1y (over a year ago)"
            )
        })?;
        self.changed = Some(self.changed.unwrap_or(Range::ALL).and(range));
        Ok(())
    }

    pub fn add_size(&mut self, value: &str) -> Result<(), String> {
        let range = parse_size_range(value).ok_or_else(|| {
            format!(
                "Cannot understand size:{value}. Examples: size:100M (at least 100 MiB), size:..10K (at most), \
                 size:1M..1G"
            )
        })?;
        self.size = Some(self.size.unwrap_or(Range::ALL).and(range));
        Ok(())
    }
}

/// Split `a..b`; either end may be missing, but not both.
fn split_range(value: &str) -> Option<(Option<&str>, Option<&str>)> {
    let (a, b) = value.split_once("..")?;
    let end = |s: &'static str, v| if v == s { None } else { Some(v) };
    match (end("", a), end("", b)) {
        (None, None) => None,
        ends => Some(ends),
    }
}

fn parse_changed(value: &str, now: i64) -> Option<Range> {
    let value = value.to_ascii_lowercase();
    let secs = |min: Option<i64>, max: Option<i64>| Range {
        min: min.map_or(i64::MIN, |s| s.saturating_mul(NS)),
        // Up to, but not including, `max`.
        max: max.map_or(i64::MAX, |s| s.saturating_mul(NS).saturating_sub(1)),
    };
    if value.contains("..") {
        let (from, to) = split_range(&value)?;
        // A day as the end of a range is included as a whole.
        let min = from
            .map(|v| parse_period(v, now).map(|p| p.0))
            .map_or(Some(None), |v| v.map(Some))?;
        let max = to
            .map(|v| parse_period(v, now).map(|p| p.1))
            .map_or(Some(None), |v| v.map(Some))?;
        return Some(secs(min, max));
    }
    if let Some(age) = value.strip_prefix('>') {
        return Some(secs(None, Some(now.checked_sub(parse_duration(age)?)?)));
    }
    let recent = value.strip_prefix('<').unwrap_or(&value);
    if let Some(age) = parse_duration(recent) {
        return Some(secs(Some(now.checked_sub(age)?), None));
    }
    if value.starts_with('<') {
        return None;
    }
    let (min, max) = parse_period(&value, now)?;
    Some(secs(Some(min), Some(max)))
}

/// Start and end of a day, or twice the same moment for an age such as `7d`.
fn parse_period(value: &str, now: i64) -> Option<(i64, i64)> {
    if let Some(age) = parse_duration(value) {
        let at = now.checked_sub(age)?;
        return Some((at, at));
    }
    let (year, month, day) = match value {
        "today" | "yesterday" => {
            let label = format_timestamp_local(now);
            let (y, m, d) = parse_date(label.get(..10)?)?;
            (y, m, if value == "today" { d } else { d - 1 })
        }
        _ => parse_date(value)?,
    };
    Some((
        local_midnight(year, month, day)?,
        local_midnight(year, month, day + 1)?,
    ))
}

/// An age such as `30m`, `12h`, `7d`, `2w` or `1y`, in seconds.
fn parse_duration(value: &str) -> Option<i64> {
    let digits = value.find(|c: char| !c.is_ascii_digit())?;
    let number: i64 = value[..digits].parse().ok()?;
    let unit = match &value[digits..] {
        "m" | "min" => 60,
        "h" => 3_600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        "y" => 365 * 86_400,
        _ => return None,
    };
    number.checked_mul(unit)
}

fn parse_date(value: &str) -> Option<(i32, i32, i32)> {
    let mut parts = value.split('-');
    let mut next = |len: usize| {
        let part = parts.next()?;
        (part.len() == len && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<i32>().ok())?
    };
    let (year, month, day) = (next(4)?, next(2)?, next(2)?);
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        2 => 28 + i32::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    (parts.next().is_none() && (1..=days).contains(&day)).then_some((year, month, day))
}

/// When the day begins. `day` may be one too low or too high, which gives a day in the next month.
fn local_midnight(year: i32, month: i32, day: i32) -> Option<i64> {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_isdst = -1;
    let at = unsafe { libc::mktime(&mut tm) };
    #[allow(clippy::unnecessary_cast)]
    (at != -1).then_some(at as i64)
}

fn parse_size_range(value: &str) -> Option<Range> {
    if value.contains("..") {
        let (from, to) = split_range(value)?;
        return Some(Range {
            min: from.map_or(Some(0), parse_size)?,
            max: to.map_or(Some(i64::MAX), parse_size)?,
        });
    }
    if let Some(max) = value.strip_prefix('<') {
        return Some(Range {
            min: 0,
            max: parse_size(max)?.saturating_sub(1),
        });
    }
    if let Some(min) = value.strip_prefix('>') {
        return Some(Range {
            min: parse_size(min)?.saturating_add(1),
            max: i64::MAX,
        });
    }
    Some(Range {
        min: parse_size(value)?,
        max: i64::MAX,
    })
}

/// A size such as `500`, `10K`, `1.5G` or `20MiB`, in units of 1024 like the sizes shown.
fn parse_size(value: &str) -> Option<i64> {
    let digits = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let number: f64 = value[..digits].parse().ok()?;
    let power = match value[digits..].to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 1,
        "m" | "mb" | "mib" => 2,
        "g" | "gb" | "gib" => 3,
        "t" | "tb" | "tib" => 4,
        _ => return None,
    };
    Some((number * 1024f64.powi(power)) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn changed(value: &str) -> Option<(i64, i64)> {
        parse_changed(value, NOW).map(|r| (r.min, r.max))
    }

    #[test]
    fn ages() {
        let week_ago = (NOW - 7 * 86_400) * NS;
        assert_eq!(changed("7d"), Some((week_ago, i64::MAX)));
        assert_eq!(changed("<1w"), changed("7d"));
        assert_eq!(changed(">7d"), Some((i64::MIN, week_ago - 1)));
        assert_eq!(changed("..7D"), changed(">7d"));
        assert_eq!(changed("7d.."), changed("7d"));
        assert_eq!(
            changed("2w..1w"),
            Some((week_ago - 7 * 86_400 * NS, week_ago - 1))
        );
    }

    #[test]
    fn days() {
        let day = |s: &str| {
            let (min, max) = changed(s).unwrap();
            (Detail::Changed.format(min), Detail::Changed.format(max))
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            day("2026-12-01"),
            pair("2026-12-01 00:00", "2026-12-01 23:59")
        );
        assert_eq!(
            day("2024-02-29"),
            pair("2024-02-29 00:00", "2024-02-29 23:59")
        );
        assert_eq!(
            day("2026-11-30..2026-12-31"),
            pair("2026-11-30 00:00", "2026-12-31 23:59")
        );
        assert_eq!(changed("2026-12-01..").unwrap().1, i64::MAX);

        let (today, yesterday) = (changed("today").unwrap(), changed("yesterday").unwrap());
        assert!(today.0 <= NOW * NS && NOW * NS <= today.1);
        assert_eq!(yesterday.1 + 1, today.0);
    }

    #[test]
    fn sizes() {
        let size = |v: &str| parse_size_range(v).map(|r| (r.min, r.max));
        assert_eq!(size("100M"), Some((100 << 20, i64::MAX)));
        assert_eq!(size(">1k"), Some((1025, i64::MAX)));
        assert_eq!(size("<1KiB"), Some((0, 1023)));
        assert_eq!(size("..1.5g"), Some((0, 3 << 29)));
        assert_eq!(size("1M..1G"), Some((1 << 20, 1 << 30)));
        assert_eq!(size("0..0"), Some((0, 0)));
    }

    #[test]
    fn rejects_what_it_does_not_understand() {
        for value in [
            "",
            "7",
            "d",
            "7x",
            "<",
            ">",
            "..",
            "<today",
            "2026-13-01",
            "2026-02-30",
            "2026-1-1",
            "7d..x",
            "-7d",
            "99999999999999999d",
        ] {
            assert_eq!(changed(value), None, "{value}");
        }
        for value in ["", "M", "1X", "..", "1.2.3M", "-1", "<", "å"] {
            assert_eq!(parse_size_range(value), None, "{value}");
        }
        assert!(FileFilter::default().add_token("report:7d").is_none());
        assert!(matches!(
            FileFilter::default().add_token("SIZE:x"),
            Some(Err(_))
        ));
    }

    #[test]
    fn repeated_filters_must_all_match() {
        let mut filter = FileFilter::default();
        filter.add_size("1K").unwrap();
        filter.add_size("..2K").unwrap();
        assert_eq!(
            filter.size,
            Some(Range {
                min: 1024,
                max: 2048
            })
        );
    }
}
