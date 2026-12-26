use anyhow::{Result, anyhow, bail};
use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};

use crate::model::add_seconds;

pub fn parse_clock(input: &str) -> Option<NaiveTime> {
    let s = input.trim();
    if s.is_empty() || !s.is_ascii() {
        return None;
    }
    let (hour, minute) = if let Some((h, m)) = s.split_once(':') {
        if m.contains(':')
            || !h.chars().all(|c| c.is_ascii_digit())
            || !m.chars().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        (h, m)
    } else if s.len() == 4 || s.len() == 3 {
        if !s.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let split = s.len() - 2;
        (&s[..split], &s[split..])
    } else {
        return None;
    };
    let h: u32 = if hour.is_empty() {
        0
    } else {
        hour.parse().ok()?
    };
    let m: u32 = if minute.is_empty() {
        0
    } else {
        minute.parse().ok()?
    };
    if h >= 24 || m >= 60 {
        return None;
    }
    NaiveTime::from_hms_opt(h, m, 0)
}

pub fn parse_date(input: &str) -> Option<NaiveDate> {
    let s = input.trim();
    if s.contains('-') {
        let mut it = s.split('-');
        let y: i32 = it.next()?.parse().ok()?;
        let m: u32 = it.next()?.parse().ok()?;
        let d: u32 = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        return NaiveDate::from_ymd_opt(y, m, d);
    }
    if s.contains('/') {
        let mut it = s.split('/');
        let m: u32 = it.next()?.parse().ok()?;
        let d: u32 = it.next()?.parse().ok()?;
        let y: i32 = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        return NaiveDate::from_ymd_opt(y, m, d);
    }
    if s.contains('.') {
        let mut it = s.split('.');
        let d: u32 = it.next()?.parse().ok()?;
        let m: u32 = it.next()?.parse().ok()?;
        let y: i32 = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        return NaiveDate::from_ymd_opt(y, m, d);
    }
    None
}

fn parse_date_time_parts(input: &str) -> Option<(NaiveDate, Option<NaiveTime>, bool)> {
    let parts: Vec<&str> = input.split_whitespace().collect();
    match parts.as_slice() {
        [date] => Some((parse_date(date)?, None, true)),
        [date, time] => Some((parse_date(date)?, Some(parse_clock(time)?), false)),
        _ => None,
    }
}

pub fn parse_start(input: &str, base_date: NaiveDate) -> Result<NaiveDateTime> {
    let s = input.trim();
    if let Some(time) = parse_clock(s) {
        return Ok(base_date.and_time(time));
    }
    let Some((date, time, _)) = parse_date_time_parts(s) else {
        bail!("Invalid start time.");
    };
    let Some(time) = time else {
        bail!("Invalid start time.");
    };
    Ok(date.and_time(time))
}

/// Parse a start time for edit/move prompts: the date, the time, or both may
/// be omitted, matching calcurse's `parse_datetime` in the edit flow.
pub fn parse_start_edit(input: &str, base: NaiveDateTime) -> Result<NaiveDateTime> {
    let s = input.trim();
    if s.is_empty() {
        bail!("Invalid date or time.");
    }
    if let Some(time) = parse_clock(s) {
        return Ok(base.date().and_time(time));
    }
    let Some((date, time, _)) = parse_date_time_parts(s) else {
        bail!("Invalid date or time.");
    };
    Ok(date.and_time(time.unwrap_or(base.time())))
}

pub fn parse_end(input: &str, start: NaiveDateTime) -> Result<NaiveDateTime> {
    let s = input.trim();
    if s.is_empty() {
        return Ok(start);
    }
    if let Some(rest) = s.strip_prefix('+') {
        let secs = parse_duration(rest).ok_or_else(|| anyhow!("Invalid time or duration."))?;
        return Ok(add_seconds(start, secs));
    }
    if let Some(time) = parse_clock(s) {
        let mut end = start.date().and_time(time);
        if end < start {
            let next = start
                .date()
                .succ_opt()
                .ok_or_else(|| anyhow!("Invalid date."))?;
            end = next.and_time(time);
        }
        return Ok(end);
    }
    let Some((date, time, date_only)) = parse_date_time_parts(s) else {
        bail!("Invalid time or duration.");
    };
    let end = if let Some(time) = time {
        date.and_time(time)
    } else if date_only {
        date.and_time(start.time())
    } else {
        bail!("Invalid date.");
    };
    if end < start {
        bail!("Invalid date: end time must come after start time.");
    }
    Ok(end)
}

pub fn parse_duration(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if s.contains(':') {
        let (h, m) = s.split_once(':')?;
        if m.contains(':')
            || !h.chars().all(|c| c.is_ascii_digit())
            || !m.chars().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        let h: i64 = if h.is_empty() { 0 } else { h.parse().ok()? };
        let m: i64 = if m.is_empty() { 0 } else { m.parse().ok()? };
        if m >= 60 {
            return None;
        }
        return h.checked_mul(3600)?.checked_add(m.checked_mul(60)?);
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        let minutes: i64 = s.parse().ok()?;
        return minutes.checked_mul(60);
    }
    let mut total = 0i64;
    let mut number = String::new();
    let mut saw_unit = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let value: i64 = number.parse().ok()?;
        number.clear();
        let mult = match c.to_ascii_lowercase() {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            _ => return None,
        };
        total = total.checked_add(value.checked_mul(mult)?)?;
        saw_unit = true;
    }
    if !number.is_empty() || !saw_unit {
        return None;
    }
    Some(total)
}

pub fn add_days_checked(date: NaiveDate, seconds: i64) -> Result<NaiveDateTime> {
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow!("Invalid date."))?;
    Ok(add_seconds(midnight, seconds))
}

pub fn shift_month(date: NaiveDate, delta_months: i32) -> NaiveDate {
    use chrono::Datelike;
    let total = date.year() * 12 + date.month0() as i32 + delta_months;
    let year = total.div_euclid(12);
    let month = total.rem_euclid(12) as u32 + 1;
    let last = crate::model::days_in_month(NaiveDate::from_ymd_opt(year, month, 1).unwrap_or(date));
    let day = date.day().min(last);
    NaiveDate::from_ymd_opt(year, month, day).unwrap_or(date)
}

pub fn shift_year(date: NaiveDate, delta: i32) -> NaiveDate {
    use chrono::Datelike;
    let year = date.year() + delta;
    let month = date.month();
    let day = date.day();
    NaiveDate::from_ymd_opt(year, month, 1)
        .map(|first| {
            let clamp = day.min(crate::model::days_in_month(first));
            NaiveDate::from_ymd_opt(year, month, clamp).unwrap_or(date)
        })
        .unwrap_or(date)
}

pub fn days_shift(date: NaiveDate, days: i64) -> NaiveDate {
    let Some(delta) = Duration::try_days(days) else {
        return date;
    };
    date.checked_add_signed(delta).unwrap_or(date)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn parses_clock_variants() {
        assert_eq!(parse_clock("09:05"), NaiveTime::from_hms_opt(9, 5, 0));
        assert_eq!(parse_clock("9:"), NaiveTime::from_hms_opt(9, 0, 0));
        assert_eq!(parse_clock(":30"), NaiveTime::from_hms_opt(0, 30, 0));
        assert_eq!(parse_clock("905"), NaiveTime::from_hms_opt(9, 5, 0));
        assert_eq!(parse_clock("0905"), NaiveTime::from_hms_opt(9, 5, 0));
        assert!(parse_clock("24:00").is_none());
        assert!(parse_clock("9:60").is_none());
        assert!(parse_clock("9:5:1").is_none());
    }

    #[test]
    fn parses_start_with_date_and_time() {
        assert_eq!(
            parse_start("10:30", d(2026, 12, 24)).unwrap(),
            d(2026, 12, 24).and_hms_opt(10, 30, 0).unwrap()
        );
        assert_eq!(
            parse_start("2026-12-25 11:15", d(2026, 12, 24)).unwrap(),
            d(2026, 12, 25).and_hms_opt(11, 15, 0).unwrap()
        );
        assert!(parse_start("25.12.2026", d(2026, 12, 24)).is_err());
    }

    #[test]
    fn edit_start_accepts_date_or_time_and_preserves_the_other() {
        let base = d(2026, 12, 24).and_hms_opt(9, 30, 0).unwrap();
        assert_eq!(
            parse_start_edit("10:45", base).unwrap(),
            d(2026, 12, 24).and_hms_opt(10, 45, 0).unwrap()
        );
        assert_eq!(
            parse_start_edit("2026-12-31", base).unwrap(),
            d(2026, 12, 31).and_hms_opt(9, 30, 0).unwrap()
        );
        assert_eq!(
            parse_start_edit("2026-12-31 08:00", base).unwrap(),
            d(2026, 12, 31).and_hms_opt(8, 0, 0).unwrap()
        );
        assert!(parse_start_edit("garbage", base).is_err());
    }

    #[test]
    fn parses_end_time_date_and_duration() {
        let start = d(2026, 12, 24).and_hms_opt(23, 30, 0).unwrap();
        assert_eq!(parse_end("", start).unwrap(), start);
        assert_eq!(
            parse_end("01:00", start).unwrap(),
            d(2026, 12, 25).and_hms_opt(1, 0, 0).unwrap()
        );
        assert_eq!(
            parse_end("+30", start).unwrap(),
            d(2026, 12, 25).and_hms_opt(0, 0, 0).unwrap()
        );
        assert_eq!(
            parse_end("+1:30", start).unwrap(),
            d(2026, 12, 25).and_hms_opt(1, 0, 0).unwrap()
        );
        assert_eq!(
            parse_end("+1d2h15m", start).unwrap(),
            d(2026, 12, 26).and_hms_opt(1, 45, 0).unwrap()
        );
        assert_eq!(
            parse_end("23:00", start).unwrap(),
            d(2026, 12, 25).and_hms_opt(23, 0, 0).unwrap()
        );
        assert!(parse_end("2026-12-24 23:00", start).is_err());
    }

    #[test]
    fn shifts_months_and_years_clamping_dates() {
        assert_eq!(shift_month(d(2024, 1, 31), 1), d(2024, 2, 29));
        assert_eq!(shift_month(d(2025, 1, 31), 1), d(2025, 2, 28));
        assert_eq!(shift_year(d(2024, 2, 29), 1), d(2025, 2, 28));
    }

    #[test]
    fn rejects_overflowing_duration_and_date_shift() {
        assert_eq!(parse_duration("9223372036854775807h"), None);
        assert_eq!(parse_duration("9223372036854775807"), None);
        assert_eq!(days_shift(NaiveDate::MAX, 1), NaiveDate::MAX);
        assert_eq!(days_shift(NaiveDate::MIN, -1), NaiveDate::MIN);
    }
}
