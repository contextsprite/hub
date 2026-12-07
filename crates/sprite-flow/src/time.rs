//! Lengths of time and repeating times, as a workflow writes them.

use chrono::{DateTime, Datelike, Duration, FixedOffset, Months, NaiveTime, TimeZone, Weekday};
use serde::{Deserialize, Serialize};

pub type Moment = DateTime<FixedOffset>;

/// A length of time such as `30m`, `24h`, `3d`, `2w`, `6mo` or `1y`.
/// Months and years are counted on the calendar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Span {
    Seconds(f64),
    Months(u32),
}

pub fn span(text: &str) -> Result<Span, String> {
    let t = text.trim();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let bad = || format!("bad length of time \"{text}\": use for example 30m, 24h, 3d, 2w, 6mo, 1y");
    let n: f64 = t[..split].parse().map_err(|_| bad())?;
    Ok(match t[split..].trim() {
        "s" => Span::Seconds(n),
        "m" | "min" => Span::Seconds(n * 60.0),
        "h" => Span::Seconds(n * 3600.0),
        "d" => Span::Seconds(n * 86_400.0),
        "w" => Span::Seconds(n * 604_800.0),
        "mo" => Span::Months(n as u32),
        "y" => Span::Months(n as u32 * 12),
        _ => return Err(bad()),
    })
}

/// `t` moved on by a length of time, or back with `sign` -1.
pub fn add(t: Moment, text: &str, sign: i32) -> Result<Moment, String> {
    Ok(match span(text)? {
        Span::Seconds(s) => t + Duration::milliseconds((s * 1000.0) as i64 * sign as i64),
        Span::Months(m) if sign >= 0 => t.checked_add_months(Months::new(m)).unwrap_or(t),
        Span::Months(m) => t.checked_sub_months(Months::new(m)).unwrap_or(t),
    })
}

/// The length in seconds; a month counts as 30 days.
pub fn seconds(text: &str) -> Result<u64, String> {
    Ok(match span(text)? {
        Span::Seconds(s) => s as u64,
        Span::Months(m) => m as u64 * 30 * 86_400,
    })
}

/// A length of time in words: `90m` is "1 h 30 min".
pub fn span_words(text: &str) -> String {
    let Ok(parsed) = span(text) else { return text.to_string() };
    match parsed {
        Span::Months(12) => "1 year".into(),
        Span::Months(m) if m % 12 == 0 => format!("{} years", m / 12),
        Span::Months(1) => "1 month".into(),
        Span::Months(m) => format!("{m} months"),
        Span::Seconds(s) => {
            let s = s as u64;
            let unit = |n: u64, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
            match s {
                s if s < 60 => format!("{s} s"),
                s if s < 3600 => format!("{} min", s / 60),
                s if s < 86_400 && s % 3600 == 0 => format!("{} h", s / 3600),
                s if s < 86_400 => format!("{} h {} min", s / 3600, s % 3600 / 60),
                s if s % 604_800 == 0 => unit(s / 604_800, "week", "weeks"),
                s if s % 86_400 == 0 => unit(s / 86_400, "day", "days"),
                s => format!("{} d {} h", s / 86_400, s % 86_400 / 3600),
            }
        }
    }
}

/// A moment as a workflow stores it.
pub fn parse_moment(text: &str, like: &Moment) -> Option<Moment> {
    let t = text.trim();
    if let Ok(m) = DateTime::parse_from_rfc3339(t) {
        return Some(m);
    }
    // A day, or a day and time, without a zone: in the person's zone.
    let naive = chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M"))
        .ok()
        .or_else(|| chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(9, 0, 0)))?;
    like.timezone().from_local_datetime(&naive).single()
}

/// A moment counted from the day: `now`, `today` or `tomorrow` (the
/// start of that day), with ` + 3d` or ` - 12h` if wanted; or a moment
/// as [`parse_moment`] reads one.
pub fn day_moment(text: &str, now: &Moment) -> Option<Moment> {
    let t = text.trim();
    let (base, shift) = match t.find(['+', '-']).filter(|i| *i > 0 && t[..*i].trim().chars().all(char::is_alphabetic)) {
        Some(i) => (t[..i].trim(), Some((if &t[i..=i] == "-" { -1 } else { 1 }, t[i + 1..].trim()))),
        None => (t, None),
    };
    let midnight = |m: &Moment| m.timezone().from_local_datetime(&m.date_naive().and_hms_opt(0, 0, 0)?).single();
    let start = match base.to_lowercase().as_str() {
        "now" => *now,
        "today" => midnight(now)?,
        "tomorrow" => midnight(&(*now + Duration::days(1)))?,
        _ if shift.is_none() => return parse_moment(t, now),
        _ => return None,
    };
    match shift {
        Some((sign, length)) => add(start, length, sign).ok(),
        None => Some(start),
    }
}

pub fn iso(t: &Moment) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

pub const WEEKDAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];

pub fn weekday(name: &str) -> Option<Weekday> {
    let short = name.trim().to_lowercase();
    WEEKDAYS
        .iter()
        .position(|d| short.len() >= 3 && d.starts_with(&short[..3]))
        .and_then(|i| Weekday::try_from(i as u8).ok())
}

/// A repeating time: every day, week, month or year, at a time of day.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Every {
    /// `daily`, `weekly`, `monthly` or `yearly`.
    pub freq: String,
    /// Every how many: 2 with `weekly` is every other week.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u32>,
    /// The time of day as `HH:MM`, in the person's zone. Default 09:00.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekday: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub month: Option<u32>,
}

impl Every {
    pub fn time(&self) -> Result<NaiveTime, String> {
        let at = self.at.as_deref().unwrap_or("09:00");
        NaiveTime::parse_from_str(at, "%H:%M").map_err(|_| format!("\"{at}\" is not a time of day; write HH:MM"))
    }

    pub fn check(&self) -> Result<(), String> {
        self.time()?;
        match self.freq.as_str() {
            "daily" => Ok(()),
            "weekly" => match self.weekday.as_deref().map(weekday) {
                Some(None) => Err("weekday is a day of the week, such as monday".into()),
                _ => Ok(()),
            },
            "monthly" | "yearly" => {
                if self.day.is_some_and(|d| !(1..=31).contains(&d)) || self.month.is_some_and(|m| !(1..=12).contains(&m)) {
                    return Err("day is 1 to 31 and month is 1 to 12".into());
                }
                Ok(())
            }
            other => Err(format!("freq is daily, weekly, monthly or yearly, not \"{other}\"")),
        }
    }

    /// The time of the run after the one at `last`: with an interval of
    /// 2, every other such time.
    pub fn after_run(&self, last: &Moment) -> Moment {
        let mut t = self.next(last);
        for _ in 1..self.interval.unwrap_or(1).max(1) {
            t = self.next(&t);
        }
        t
    }

    /// The first such time after `after`.
    pub fn next(&self, after: &Moment) -> Moment {
        let time = self.time().unwrap_or(NaiveTime::from_hms_opt(9, 0, 0).expect("a time"));
        let zone = after.timezone();
        let at = |date: chrono::NaiveDate| zone.from_local_datetime(&date.and_time(time)).earliest();
        let mut date = after.date_naive();
        let wanted_day = self.day.unwrap_or(1);
        let clamp = |y: i32, m: u32| {
            (1..=wanted_day.min(31))
                .rev()
                .find_map(|d| chrono::NaiveDate::from_ymd_opt(y, m, d))
                .expect("a month has a first day")
        };
        // Step day by day (or month by month) to the first match after `after`.
        for _ in 0..800 {
            let fits = match self.freq.as_str() {
                "weekly" => self.weekday.as_deref().and_then(weekday).is_none_or(|d| date.weekday() == d),
                "monthly" => date == clamp(date.year(), date.month()),
                "yearly" => date == clamp(date.year(), self.month.unwrap_or(1)),
                _ => true,
            };
            if fits
                && let Some(t) = at(date)
                && t > *after
            {
                return t;
            }
            date = date.succ_opt().unwrap_or(date);
        }
        *after + Duration::days(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Moment {
        DateTime::parse_from_rfc3339(text).unwrap()
    }

    #[test]
    fn lengths_of_time() {
        let t = at("2026-01-31T10:00:00+01:00");
        assert_eq!(iso(&add(t, "90m", 1).unwrap()), "2026-01-31T11:30:00+01:00");
        assert_eq!(iso(&add(t, "2d", -1).unwrap()), "2026-01-29T10:00:00+01:00");
        assert_eq!(iso(&add(t, "1mo", 1).unwrap()), "2026-02-28T10:00:00+01:00");
        assert_eq!(iso(&add(t, "1y", 1).unwrap()), "2027-01-31T10:00:00+01:00");
        assert!(add(t, "soon", 1).is_err());
        assert_eq!(
            (span_words("90m"), span_words("48h"), span_words("2w"), span_words("6mo")),
            ("1 h 30 min".into(), "2 days".into(), "2 weeks".into(), "6 months".into())
        );
        assert_eq!(seconds("15m").unwrap(), 900);
    }

    #[test]
    fn repeating_times() {
        let wed = at("2026-12-09T10:00:00+01:00");
        let every = |freq: &str, at: &str| Every {
            freq: freq.into(),
            at: Some(at.into()),
            ..Default::default()
        };
        assert_eq!(iso(&every("daily", "09:00").next(&wed)), "2026-12-10T09:00:00+01:00");
        assert_eq!(iso(&every("daily", "18:30").next(&wed)), "2026-12-09T18:30:00+01:00");
        let monday = Every {
            weekday: Some("mon".into()),
            ..every("weekly", "07:00")
        };
        assert_eq!(iso(&monday.next(&wed)), "2026-12-14T07:00:00+01:00");
        let rent = Every {
            day: Some(31),
            ..every("monthly", "09:00")
        };
        assert_eq!(iso(&rent.next(&wed)), "2026-12-31T09:00:00+01:00");
        assert_eq!(iso(&rent.next(&at("2027-02-01T00:00:00+01:00"))), "2027-02-28T09:00:00+01:00");
        assert!(every("hourly", "09:00").check().is_err());
        assert!(every("daily", "9am").check().is_err());
    }
}
