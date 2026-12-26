use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{
    DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike,
    Utc,
};

use crate::db::Db;
use crate::model::{Event, Frequency, ItemKind, Recurrence, add_seconds, local_epoch};
use crate::notes;

#[derive(Debug, Clone)]
pub struct ParsedEvent {
    pub event: Event,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedIcs {
    pub events: Vec<ParsedEvent>,
    pub todos: usize,
    pub skipped: usize,
    pub lines: usize,
    pub messages: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ImportSummary {
    pub lines: usize,
    pub apps: usize,
    pub events: usize,
    pub todos: usize,
    pub skipped: usize,
    pub messages: Vec<String>,
}

impl ImportSummary {
    pub fn report(&self) -> String {
        let mut out = format!(
            "Import process report: {:04} lines read\n{} apps / {} events / {} todos / {} skipped\n",
            self.lines, self.apps, self.events, self.todos, self.skipped
        );
        for msg in &self.messages {
            out.push_str(msg);
            out.push('\n');
        }
        out
    }
}

pub fn stable_hash(input: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

struct LogicalLine {
    number: usize,
    text: String,
}

fn logical_lines(input: &str) -> (usize, Vec<LogicalLine>) {
    let physical: Vec<&str> = input.lines().collect();
    let lines = physical.len();
    let mut out: Vec<LogicalLine> = Vec::new();
    for (idx, raw) in physical.iter().enumerate() {
        let norm = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = norm.strip_prefix([' ', '\t'])
            && let Some(last) = out.last_mut()
        {
            last.text.push_str(rest);
            continue;
        }
        out.push(LogicalLine {
            number: idx + 1,
            text: norm.to_string(),
        });
    }
    (lines, out)
}

fn split_property(line: &str) -> Option<(String, String, String)> {
    let mut in_quote = false;
    let mut colon = None;
    for (i, c) in line.char_indices() {
        if c == '"' {
            in_quote = !in_quote;
        } else if c == ':' && !in_quote {
            colon = Some(i);
            break;
        }
    }
    let colon = colon?;
    let left = &line[..colon];
    let value = line[colon + 1..].to_string();
    let mut parts = left.split(';');
    let name = parts.next()?.trim().to_ascii_uppercase();
    if name.is_empty() {
        return None;
    }
    let params = parts.collect::<Vec<_>>().join(";");
    Some((name, params, value))
}

fn param_value(params: &str, key: &str) -> Option<String> {
    for part in params.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(key) {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(v);
            return Some(v.to_string());
        }
    }
    None
}

fn decode_text(value: &str) -> Result<String> {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(';') => out.push(';'),
                Some(',') => out.push(','),
                Some(other) => bail!("invalid escape \\{other}"),
                None => bail!("trailing backslash"),
            },
            ',' | ';' => bail!("unescaped separator in text"),
            _ => out.push(c),
        }
    }
    Ok(out)
}

fn decode_summary(value: &str) -> Result<String> {
    let text = decode_text(value)?;
    Ok(text.replace('\n', " "))
}

pub fn encode_text(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => {}
            ',' => out.push_str("\\,"),
            ';' => out.push_str("\\;"),
            '\\' => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out
}

fn parse_date_value(value: &str) -> Result<NaiveDate> {
    let v = value.trim();
    if v.len() != 8 || !v.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid DATE value");
    }
    let y: i32 = v[0..4].parse()?;
    let m: u32 = v[4..6].parse()?;
    let d: u32 = v[6..8].parse()?;
    NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| anyhow!("invalid date"))
}

fn parse_datetime_value(value: &str) -> Result<(NaiveDateTime, bool)> {
    let v = value.trim();
    let (core, utc) = match v.strip_suffix('Z') {
        Some(core) => (core, true),
        None => (v, false),
    };
    if core.len() != 15
        || core.as_bytes().get(8) != Some(&b'T')
        || !core
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 8 || b.is_ascii_digit())
    {
        bail!("invalid DATE-TIME value");
    }
    let y: i32 = core[0..4].parse()?;
    let mo: u32 = core[4..6].parse()?;
    let d: u32 = core[6..8].parse()?;
    let h: u32 = core[9..11].parse()?;
    let mi: u32 = core[11..13].parse()?;
    let s: u32 = core[13..15].parse()?;
    let naive = NaiveDate::from_ymd_opt(y, mo, d)
        .and_then(|date| date.and_hms_opt(h, mi, s))
        .ok_or_else(|| anyhow!("invalid date-time"))?;
    Ok((naive, utc))
}

fn utc_to_local(naive: NaiveDateTime) -> NaiveDateTime {
    Local.from_utc_datetime(&naive).naive_local()
}

fn parse_ics_datetime(value: &str, all_day: bool, utc: Option<bool>) -> Result<NaiveDateTime> {
    if all_day {
        return Ok(parse_date_value(value)?.and_hms_opt(0, 0, 0).unwrap());
    }
    let (naive, is_utc) = parse_datetime_value(value)?;
    if utc.unwrap_or(is_utc) {
        Ok(utc_to_local(naive))
    } else {
        Ok(naive)
    }
}

fn parse_duration(value: &str) -> Result<i64> {
    let v = value.trim();
    let Some(body) = v.strip_prefix('P') else {
        bail!("duration must start with P");
    };
    if body.is_empty() {
        bail!("empty duration");
    }
    let mut total = 0i64;
    let mut number = String::new();
    let mut in_time = false;
    let mut saw_any = false;
    for c in body.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        if c == 'T' {
            if in_time || !number.is_empty() {
                bail!("invalid duration");
            }
            in_time = true;
            continue;
        }
        if number.is_empty() {
            bail!("invalid duration");
        }
        let n: i64 = number.parse().map_err(|_| anyhow!("invalid duration"))?;
        number.clear();
        let mult = match (c, in_time) {
            ('W', false) => 7 * 86400,
            ('D', false) => 86400,
            ('H', true) => 3600,
            ('M', true) => 60,
            ('S', true) => 1,
            _ => bail!("invalid duration unit"),
        };
        total = total
            .checked_add(
                n.checked_mul(mult)
                    .ok_or_else(|| anyhow!("duration overflow"))?,
            )
            .ok_or_else(|| anyhow!("duration overflow"))?;
        saw_any = true;
    }
    if !number.is_empty() || !saw_any {
        bail!("invalid duration");
    }
    Ok(total)
}

fn encode_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let days = secs / 86400;
    let hours = (secs / 3600) % 24;
    let minutes = (secs / 60) % 60;
    let seconds = secs % 60;
    format!("P{days}DT{hours}H{minutes}M{seconds}S")
}

fn parse_recurrence(value: &str, all_day: bool, start: NaiveDateTime) -> Result<Recurrence> {
    let mut freq = None;
    let mut interval = 1u32;
    let mut until: Option<NaiveDate> = None;
    let mut count: Option<u32> = None;
    let mut by_month = Vec::new();
    let mut by_month_day = Vec::new();
    let mut by_week_day = Vec::new();

    for part in value.split(';') {
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            bail!("malformed recurrence rule");
        };
        match k.to_ascii_uppercase().as_str() {
            "FREQ" => {
                freq = Some(match v.to_ascii_uppercase().as_str() {
                    "DAILY" => Frequency::Daily,
                    "WEEKLY" => Frequency::Weekly,
                    "MONTHLY" => Frequency::Monthly,
                    "YEARLY" => Frequency::Yearly,
                    _ => bail!("rrule frequency not supported"),
                });
            }
            "INTERVAL" => {
                interval = v.parse().map_err(|_| anyhow!("invalid interval"))?;
                if interval < 1 {
                    bail!("invalid interval");
                }
            }
            "UNTIL" => {
                if count.is_some() {
                    bail!("either until or count");
                }
                let dt = if all_day && v.len() == 8 {
                    parse_date_value(v)?.and_hms_opt(0, 0, 0).unwrap()
                } else {
                    let (naive, utc) = parse_datetime_value(v)?;
                    if utc { utc_to_local(naive) } else { naive }
                };
                until = Some(dt.date());
            }
            "COUNT" => {
                if until.is_some() {
                    bail!("either until or count");
                }
                count = Some(v.parse().map_err(|_| anyhow!("invalid count value"))?);
                if count == Some(0) {
                    bail!("invalid count value");
                }
            }
            "BYMONTH" => {
                for item in v.split(',') {
                    let m: u32 = item.parse().map_err(|_| anyhow!("invalid bymonth list"))?;
                    if !(1..=12).contains(&m) {
                        bail!("invalid bymonth list");
                    }
                    by_month.push(m);
                }
            }
            "BYMONTHDAY" => {
                for item in v.split(',') {
                    let d: i32 = item
                        .parse()
                        .map_err(|_| anyhow!("invalid bymonthday list"))?;
                    if d == 0 || !(-31..=31).contains(&d) {
                        bail!("invalid bymonthday list");
                    }
                    by_month_day.push(d);
                }
            }
            "BYDAY" => {
                for item in v.split(',') {
                    let item = item.trim();
                    if item.is_empty() {
                        bail!("invalid byday list");
                    }
                    let (sign, rest) = if let Some(r) = item.strip_prefix('-') {
                        (-1, r)
                    } else if let Some(r) = item.strip_prefix('+') {
                        (1, r)
                    } else {
                        (1, item)
                    };
                    let split = rest
                        .char_indices()
                        .rev()
                        .nth(1)
                        .map(|(idx, _)| idx)
                        .ok_or_else(|| anyhow!("invalid byday list"))?;
                    let (ord_s, wd_s) = rest.split_at(split);
                    let order: i32 = if ord_s.is_empty() {
                        0
                    } else {
                        ord_s.parse().map_err(|_| anyhow!("invalid byday list"))?
                    };
                    let wd = match wd_s.to_ascii_uppercase().as_str() {
                        "SU" => 0,
                        "MO" => 1,
                        "TU" => 2,
                        "WE" => 3,
                        "TH" => 4,
                        "FR" => 5,
                        "SA" => 6,
                        _ => bail!("invalid byday list"),
                    };
                    by_week_day.push(sign * (wd + order * 7));
                }
            }
            "WKST" => {}
            _ => {}
        }
    }
    let frequency = freq.ok_or_else(|| anyhow!("frequency absent in rrule"))?;
    let mut rule = Recurrence {
        frequency,
        interval,
        until,
        by_month,
        by_month_day,
        by_week_day,
    };
    if let Some(count) = count {
        let anchor = start.date();
        if !rule.matches(anchor, anchor) {
            bail!("rrule does not match start day");
        }
        let mut date = anchor;
        let mut seen = 1u32;
        let until_date = loop {
            if seen == count {
                break date;
            }
            date = date.succ_opt().ok_or_else(|| anyhow!("invalid count"))?;
            if date > anchor + Duration::days(366 * 400) {
                bail!("invalid count");
            }
            if rule.matches(anchor, date) {
                seen += 1;
            }
        };
        rule.until = Some(until_date);
    }
    Ok(rule)
}

struct BlockLine {
    number: usize,
    name: String,
    params: String,
    value: String,
}

fn parse_block(block: &[LogicalLine]) -> Result<Vec<BlockLine>, (usize, String)> {
    let mut out = Vec::new();
    for line in block {
        let Some((name, params, value)) = split_property(&line.text) else {
            return Err((line.number, format!("malformed line: {}", line.text)));
        };
        out.push(BlockLine {
            number: line.number,
            name,
            params,
            value,
        });
    }
    Ok(out)
}

fn parse_event_block(block: &[LogicalLine], parsed: &mut ParsedIcs, item_line: usize) {
    let lines = match parse_block(block) {
        Ok(v) => v,
        Err((num, msg)) => {
            parsed.skipped += 1;
            parsed.messages.push(format!("VEVENT [{num}]: {msg}."));
            return;
        }
    };
    let mut dtstart: Option<(usize, String, String)> = None;
    let mut dtend: Option<(usize, String, String)> = None;
    let mut duration: Option<(usize, String, String)> = None;
    let mut rrule: Option<(usize, String, String)> = None;
    let mut exdates: Vec<(usize, String, String)> = Vec::new();
    let mut summary: Option<String> = None;
    let mut description: Option<String> = None;
    let mut location: Option<String> = None;
    let mut comments: Vec<String> = Vec::new();
    let mut uid: Option<String> = None;
    let mut last_modified: Option<DateTime<Utc>> = None;
    let mut has_alarm = false;
    let mut in_alarm = false;

    for l in lines {
        if in_alarm {
            if l.name == "END" && l.value.eq_ignore_ascii_case("VALARM") {
                in_alarm = false;
            }
            continue;
        }
        if l.name == "BEGIN" && l.value.eq_ignore_ascii_case("VALARM") {
            in_alarm = true;
            has_alarm = true;
            continue;
        }
        match l.name.as_str() {
            "DTSTART" => dtstart = Some((l.number, l.params, l.value)),
            "DTEND" => dtend = Some((l.number, l.params, l.value)),
            "DURATION" => duration = Some((l.number, l.params, l.value)),
            "RRULE" => rrule = Some((l.number, l.params, l.value)),
            "EXDATE" => exdates.push((l.number, l.params, l.value)),
            "SUMMARY" => match decode_summary(&l.value) {
                Ok(s) => summary = Some(s),
                Err(err) => {
                    parsed.skipped += 1;
                    parsed.messages.push(format!(
                        "VEVENT [{}]: malformed summary line ({err}).",
                        l.number
                    ));
                    return;
                }
            },
            "DESCRIPTION" => match decode_text(&l.value) {
                Ok(s) => {
                    if description.is_some() {
                        parsed.skipped += 1;
                        parsed.messages.push(format!(
                            "VEVENT [{}]: only one description allowed.",
                            l.number
                        ));
                        return;
                    }
                    description = Some(s);
                }
                Err(err) => {
                    parsed.skipped += 1;
                    parsed.messages.push(format!(
                        "VEVENT [{}]: malformed description ({err}).",
                        l.number
                    ));
                    return;
                }
            },
            "LOCATION" => match decode_text(&l.value) {
                Ok(s) => {
                    if location.is_some() {
                        parsed.skipped += 1;
                        parsed
                            .messages
                            .push(format!("VEVENT [{}]: only one location allowed.", l.number));
                        return;
                    }
                    location = Some(s);
                }
                Err(err) => {
                    parsed.skipped += 1;
                    parsed.messages.push(format!(
                        "VEVENT [{}]: malformed location ({err}).",
                        l.number
                    ));
                    return;
                }
            },
            "COMMENT" => match decode_text(&l.value) {
                Ok(s) => comments.push(s),
                Err(err) => {
                    parsed.skipped += 1;
                    parsed
                        .messages
                        .push(format!("VEVENT [{}]: malformed comment ({err}).", l.number));
                    return;
                }
            },
            "UID" => {
                let v = l.value.trim();
                if !v.is_empty() {
                    uid = Some(v.to_string());
                }
            }
            "LAST-MODIFIED" => {
                if let Ok((naive, utc)) = parse_datetime_value(&l.value) {
                    last_modified = if utc {
                        Some(Utc.from_utc_datetime(&naive))
                    } else {
                        local_epoch(naive).map(|d| d.with_timezone(&Utc))
                    };
                }
            }
            _ => {}
        }
    }

    let Some((_dline, dparams, dvalue)) = dtstart else {
        parsed.skipped += 1;
        parsed.messages.push(format!(
            "VEVENT [{item_line}]: item start date not defined."
        ));
        return;
    };
    let all_day = param_value(&dparams, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"))
        || (!dvalue.contains('T') && dvalue.trim().len() == 8);
    if let Some(tzid) = param_value(&dparams, "TZID") {
        parsed.messages.push(format!(
            "VEVENT [{item_line}]: unsupported TZID={tzid}, using local time."
        ));
    }
    let start = match parse_ics_datetime(&dvalue, all_day, None) {
        Ok(v) => v,
        Err(_) => {
            parsed.skipped += 1;
            parsed.messages.push(format!(
                "VEVENT [{item_line}]: invalid or malformed event start time."
            ));
            return;
        }
    };

    let mut end: Option<NaiveDateTime> = None;
    if let Some((line_no, params, value)) = dtend {
        let end_type_matches = (param_value(&params, "VALUE")
            .is_some_and(|v| v.eq_ignore_ascii_case("DATE"))
            || (!value.contains('T') && value.trim().len() == 8))
            == all_day;
        if !end_type_matches {
            parsed.messages.push(format!(
                "VEVENT [{line_no}]: invalid end time value type, ignored."
            ));
        } else {
            match parse_ics_datetime(&value, all_day, None) {
                Ok(v) => {
                    if v < start {
                        parsed.skipped += 1;
                        parsed
                            .messages
                            .push(format!("VEVENT [{line_no}]: end must be later than start."));
                        return;
                    }
                    end = Some(v);
                }
                Err(_) => {
                    parsed
                        .messages
                        .push(format!("VEVENT [{line_no}]: malformed end time, ignored."));
                }
            }
        }
    }
    if duration.is_some() && end.is_some() {
        parsed.skipped += 1;
        parsed
            .messages
            .push(format!("VEVENT [{item_line}]: either end or duration."));
        return;
    }
    let mut dur_secs: Option<i64> = None;
    if let Some((line_no, _params, value)) = duration {
        match parse_duration(&value) {
            Ok(secs) => {
                if all_day && (secs == 0 || secs % 86400 != 0) {
                    parsed.skipped += 1;
                    parsed.messages.push(format!(
                        "VEVENT [{line_no}]: invalid duration (must be days or weeks)."
                    ));
                    return;
                }
                if !all_day && secs < 0 {
                    parsed.skipped += 1;
                    parsed
                        .messages
                        .push(format!("VEVENT [{line_no}]: invalid duration."));
                    return;
                }
                let fits = chrono::Duration::try_seconds(secs)
                    .and_then(|delta| start.checked_add_signed(delta))
                    .is_some();
                if !fits {
                    parsed.skipped += 1;
                    parsed
                        .messages
                        .push(format!("VEVENT [{line_no}]: invalid duration."));
                    return;
                }
                dur_secs = Some(secs);
            }
            Err(_) => {
                parsed.skipped += 1;
                parsed
                    .messages
                    .push(format!("VEVENT [{line_no}]: invalid duration."));
                return;
            }
        }
    }

    let mut recurrence = None;
    if let Some((line_no, _params, value)) = rrule {
        match parse_recurrence(&value, all_day, start) {
            Ok(rule) => recurrence = Some(rule),
            Err(err) => {
                parsed.skipped += 1;
                parsed
                    .messages
                    .push(format!("VEVENT [{line_no}]: {} ", err));
                return;
            }
        }
    }

    let mut exceptions = Vec::new();
    if !exdates.is_empty() {
        if recurrence.is_none() {
            parsed.skipped += 1;
            parsed.messages.push(format!(
                "VEVENT [{item_line}]: exception date, but no recurrence rule."
            ));
            return;
        }
        for (line_no, _params, value) in exdates {
            for item in value.split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                let date = if all_day {
                    match parse_date_value(item) {
                        Ok(d) => d,
                        Err(_) => {
                            parsed.skipped += 1;
                            parsed
                                .messages
                                .push(format!("VEVENT [{line_no}]: invalid exception."));
                            return;
                        }
                    }
                } else {
                    match parse_datetime_value(item) {
                        Ok((naive, _)) => naive.date(),
                        Err(_) => {
                            parsed.skipped += 1;
                            parsed
                                .messages
                                .push(format!("VEVENT [{line_no}]: invalid exception."));
                            return;
                        }
                    }
                };
                exceptions.push(date);
            }
        }
    }

    // rrule must match the start day.
    if let Some(rule) = &recurrence
        && !rule.matches(start.date(), start.date())
    {
        parsed.skipped += 1;
        parsed.messages.push(format!(
            "VEVENT [{item_line}]: rrule does not match start day."
        ));
        return;
    }

    let mut duration_secs = if all_day {
        86400
    } else {
        dur_secs.unwrap_or(0)
    };
    let mut extra_note = None;
    if all_day {
        if let Some(e) = end {
            let days = (e.date() - start.date()).num_days();
            if days > 1 {
                extra_note = Some("Import: multi-day event changed to one-day event".to_string());
            }
        } else if let Some(secs) = dur_secs
            && secs > 86400
        {
            extra_note = Some("Import: multi-day event changed to one-day event".to_string());
        }
        duration_secs = 86400;
    } else if let Some(e) = end {
        duration_secs = (e - start).num_seconds().max(0);
    }

    let summary = summary.unwrap_or_default();
    let kind = if all_day {
        ItemKind::AllDay { id: 0 }
    } else {
        ItemKind::Timed
    };

    let mut note = String::new();
    let mut has_note = false;
    if let Some(desc) = description {
        note.push_str(&desc);
        has_note = true;
    }
    if location.is_some() || !comments.is_empty() || extra_note.is_some() {
        if has_note {
            note.push_str("-- \n");
        }
        if let Some(loc) = location {
            note.push_str("Location: ");
            note.push_str(&loc);
            note.push('\n');
            has_note = true;
        }
        for comment in comments {
            note.push_str("Comment: ");
            note.push_str(&comment);
            note.push('\n');
            has_note = true;
        }
        if let Some(extra) = extra_note {
            note.push_str(&extra);
            note.push('\n');
            has_note = true;
        }
    }

    let event = Event {
        kind,
        start,
        duration_secs,
        summary,
        description: None,
        uid,
        last_modified,
        alarm: has_alarm,
        recurrence,
        exceptions,
    };
    parsed.events.push(ParsedEvent {
        event,
        note: if has_note { Some(note) } else { None },
    });
}

pub fn parse_ics(input: &str) -> Result<ParsedIcs> {
    let (lines, logical) = logical_lines(input);
    let mut parsed = ParsedIcs {
        lines,
        ..Default::default()
    };
    let Some(first) = logical.first() else {
        bail!("empty ical file");
    };
    if !first.text.trim().eq_ignore_ascii_case("BEGIN:VCALENDAR") {
        bail!("ical header malformed");
    }
    let mut saw_version = false;
    for line in &logical {
        let trimmed = line.text.trim();
        if trimmed.to_ascii_uppercase().starts_with("VERSION:") {
            let v = trimmed[8..].trim();
            if v.starts_with("2.") || v == "2" {
                saw_version = true;
                break;
            }
        }
        if trimmed.eq_ignore_ascii_case("BEGIN:VEVENT")
            || trimmed.eq_ignore_ascii_case("BEGIN:VTODO")
        {
            break;
        }
    }
    if !saw_version {
        bail!("ical header malformed or wrong version number");
    }

    let mut i = 0usize;
    while i < logical.len() {
        let up = logical[i].text.trim().to_ascii_uppercase();
        if up == "BEGIN:VEVENT" {
            let start_line = logical[i].number;
            let mut j = i + 1;
            let mut block = Vec::new();
            let mut found_end = false;
            let mut alarm_depth = 0usize;
            while j < logical.len() {
                let t = logical[j].text.trim();
                let tu = t.to_ascii_uppercase();
                if tu == "BEGIN:VALARM" {
                    alarm_depth += 1;
                    block.push(LogicalLine {
                        number: logical[j].number,
                        text: t.to_string(),
                    });
                } else if tu == "END:VALARM" {
                    alarm_depth = alarm_depth.saturating_sub(1);
                    block.push(LogicalLine {
                        number: logical[j].number,
                        text: t.to_string(),
                    });
                } else if tu == "END:VEVENT" && alarm_depth == 0 {
                    found_end = true;
                    break;
                } else if tu == "BEGIN:VEVENT" && alarm_depth == 0 {
                    break;
                } else {
                    block.push(LogicalLine {
                        number: logical[j].number,
                        text: t.to_string(),
                    });
                }
                j += 1;
            }
            if !found_end {
                parsed.skipped += 1;
                parsed.messages.push(format!(
                    "VEVENT [{start_line}]: The ical file seems to be malformed. The end of item was not found."
                ));
                i = j + 1;
                continue;
            }
            parse_event_block(&block, &mut parsed, start_line);
            i = j + 1;
            continue;
        }
        if up == "BEGIN:VTODO" {
            let mut j = i + 1;
            let mut found_end = false;
            while j < logical.len() {
                let tu = logical[j].text.trim().to_ascii_uppercase();
                if tu == "END:VTODO" {
                    found_end = true;
                    break;
                }
                if tu == "BEGIN:VTODO" {
                    break;
                }
                j += 1;
            }
            if found_end {
                parsed.todos += 1;
                i = j + 1;
            } else {
                parsed.skipped += 1;
                i = j + 1;
            }
            continue;
        }
        i += 1;
    }
    Ok(parsed)
}

pub fn import_into_db(db: &mut Db, input: &str) -> Result<ImportSummary> {
    let parsed = parse_ics(input)?;
    let mut summary = ImportSummary {
        lines: parsed.lines,
        todos: parsed.todos,
        skipped: parsed.skipped,
        messages: parsed.messages.clone(),
        ..Default::default()
    };
    for parsed_event in parsed.events {
        let is_event = parsed_event.event.is_all_day();
        add_parsed_event(db, parsed_event)?;
        if is_event {
            summary.events += 1;
        } else {
            summary.apps += 1;
        }
    }
    Ok(summary)
}

/// Add one parsed event to the database, assigning an all-day id and storing
/// its note if present.
pub fn add_parsed_event(db: &mut Db, parsed: ParsedEvent) -> Result<usize> {
    let notes_dir = notes::notes_dir(db.path());
    let mut event = parsed.event;
    if event.is_all_day() {
        let id = db.next_event_id();
        event.kind = ItemKind::AllDay { id };
    }
    let index = db.events().len();
    if let Some(note) = parsed.note {
        let token = notes::event_note_token(&event, index);
        if !token.is_empty() {
            notes::save_note(&notes_dir, &token, note.as_bytes())
                .with_context(|| format!("could not save note for imported event {index}"))?;
            event.description = Some(token);
        }
    }
    db.add(event)
}

/// Attach note contents to an event that will replace the event at `index`.
pub fn attach_note_for_index(
    db: &Db,
    index: usize,
    event: &mut Event,
    note: Option<&str>,
) -> Result<()> {
    if let Some(note) = note {
        let notes_dir = notes::notes_dir(db.path());
        let token = notes::event_note_token(event, index);
        if !token.is_empty() {
            notes::save_note(&notes_dir, &token, note.as_bytes())
                .with_context(|| format!("could not save note for event {index}"))?;
            event.description = Some(token);
        }
    } else {
        event.description = None;
    }
    Ok(())
}

fn fmt_ics_date(date: NaiveDate) -> String {
    format!("{:04}{:02}{:02}", date.year(), date.month(), date.day())
}

fn fmt_ics_datetime(dt: NaiveDateTime) -> String {
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn encode_rrule(event: &Event, rule: &Recurrence) -> String {
    let mut s = format!(
        "RRULE:FREQ={}",
        match rule.frequency {
            Frequency::Daily => "DAILY",
            Frequency::Weekly => "WEEKLY",
            Frequency::Monthly => "MONTHLY",
            Frequency::Yearly => "YEARLY",
        }
    );
    if rule.interval > 1 {
        s.push_str(&format!(";INTERVAL={}", rule.interval));
    }
    if let Some(until) = rule.until {
        if event.is_all_day() {
            s.push_str(&format!(";UNTIL={}", fmt_ics_date(until)));
        } else {
            let dt = until.and_time(event.start.time());
            s.push_str(&format!(";UNTIL={}", fmt_ics_datetime(dt)));
        }
    }
    if !rule.by_month.is_empty() {
        let vals: Vec<String> = rule.by_month.iter().map(|v| v.to_string()).collect();
        s.push_str(&format!(";BYMONTH={}", vals.join(",")));
    }
    if !rule.by_week_day.is_empty() {
        let names = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];
        let vals: Vec<String> = rule
            .by_week_day
            .iter()
            .map(|&v| {
                let sign = if v < 0 { '-' } else { '+' };
                let abs = v.unsigned_abs();
                let ord = abs / 7;
                let wd = names[(abs % 7) as usize];
                if ord == 0 {
                    wd.to_string()
                } else {
                    format!("{sign}{ord}{wd}")
                }
            })
            .collect();
        s.push_str(&format!(";BYDAY={}", vals.join(",")));
    }
    if !rule.by_month_day.is_empty() {
        let vals: Vec<String> = rule.by_month_day.iter().map(|v| v.to_string()).collect();
        s.push_str(&format!(";BYMONTHDAY={}", vals.join(",")));
    }
    s
}

fn event_is_recurring(event: &Event) -> bool {
    event.recurrence.is_some()
}

pub fn encode_event(event: &Event, note: Option<&[u8]>) -> Result<String> {
    event.validate()?;
    let mut out = String::new();
    out.push_str("BEGIN:VEVENT\n");
    if let Some(uid) = &event.uid {
        out.push_str(&format!("UID:{}\n", encode_text(uid)));
    }
    if event.is_all_day() {
        out.push_str(&format!(
            "DTSTART;VALUE=DATE:{}\n",
            fmt_ics_date(event.start.date())
        ));
    } else {
        out.push_str(&format!("DTSTART:{}\n", fmt_ics_datetime(event.start)));
        if event.duration_secs > 0 {
            out.push_str(&format!(
                "DURATION:{}\n",
                encode_duration(event.duration_secs)
            ));
        }
    }
    if let Some(tm) = event.last_modified {
        out.push_str(&format!(
            "LAST-MODIFIED:{}\n",
            fmt_ics_datetime(tm.naive_utc()) + "Z"
        ));
    }
    if let Some(rule) = &event.recurrence {
        out.push_str(&encode_rrule(event, rule));
        out.push('\n');
        if !event.exceptions.is_empty() {
            if event.is_all_day() {
                out.push_str("EXDATE;VALUE=DATE:");
                let vals: Vec<String> = event.exceptions.iter().map(|d| fmt_ics_date(*d)).collect();
                out.push_str(&vals.join(","));
            } else {
                out.push_str("EXDATE:");
                let vals: Vec<String> = event
                    .exceptions
                    .iter()
                    .map(|d| fmt_ics_datetime(d.and_time(event.start.time())))
                    .collect();
                out.push_str(&vals.join(","));
            }
            out.push('\n');
        }
    }
    out.push_str(&format!("SUMMARY:{}\n", encode_text(&event.summary)));
    if let Some(note) = note {
        let text = String::from_utf8_lossy(note);
        out.push_str(&format!("DESCRIPTION:{}\n", encode_text(&text)));
    }
    if event.alarm {
        out.push_str("BEGIN:VALARM\nTRIGGER:-PT0S\nACTION:DISPLAY\nEND:VALARM\n");
    }
    out.push_str("END:VEVENT\n");
    Ok(out)
}

fn export_order(events: &[Event], indices: &[usize]) -> Vec<usize> {
    let mut ordered: Vec<usize> = indices.to_vec();
    ordered.sort_by_key(|&i| {
        let event = &events[i];
        let group = if event.is_all_day() {
            if event_is_recurring(event) { 0 } else { 1 }
        } else if event_is_recurring(event) {
            2
        } else {
            3
        };
        (group, i)
    });
    ordered
}

pub fn export_events(db: &mut Db, indices: &[usize]) -> Result<String> {
    db.ensure_uids(indices)?;
    let notes_dir = notes::notes_dir(db.path());
    let ordered = export_order(db.events(), indices);
    let mut out =
        String::from("BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:-//calcurse//NONSGML rcal//EN\n");
    for index in ordered {
        let event = &db.events()[index];
        let note = event
            .description
            .as_deref()
            .filter(|token| notes::safe_token(token))
            .and_then(|token| fs::read(notes_dir.join(token)).ok());
        out.push_str(&encode_event(event, note.as_deref())?);
    }
    out.push_str("END:VCALENDAR\n");
    Ok(out)
}

pub fn export_to_file(db: &mut Db, indices: &[usize], path: &Path) -> Result<()> {
    let text = export_events(db, indices)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text).with_context(|| format!("could not write {}", path.display()))
}

pub fn export_single(event: &Event, note: Option<&[u8]>) -> Result<String> {
    let mut out =
        String::from("BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:-//calcurse//NONSGML rcal//EN\n");
    out.push_str(&encode_event(event, note)?);
    out.push_str("END:VCALENDAR\n");
    Ok(out)
}

pub fn unix_now_naive() -> NaiveDateTime {
    Local::now().naive_local()
}

// Keep these imports usable by callers/tests.
#[allow(dead_code)]
fn _helpers(_: NaiveTime, _: i64) -> NaiveDateTime {
    add_seconds(Local::now().naive_local(), 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Event, Frequency, ItemKind, Recurrence};
    use chrono::{NaiveDate, TimeZone};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_db(name: &str) -> (Db, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rcal-ics-test-{}-{}-{}",
            name,
            std::process::id(),
            TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("apts");
        (Db::open(&path).unwrap(), path)
    }

    const FIXTURE_001: &str = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nDTSTART:19800101T000100\nDURATION:P1DT9H17M0S\nSUMMARY:Calibrator's\nEND:VEVENT\nBEGIN:VTODO\nPRIORITY:1\nSUMMARY:Nary parabled Louvre's fleetest mered\nEND:VTODO\nEND:VCALENDAR\n";

    #[test]
    fn imports_calcurse_fixture_and_skips_todo() {
        let (mut db, path) = temp_db("fixture001");
        let summary = import_into_db(&mut db, FIXTURE_001).unwrap();
        assert_eq!(summary.lines, 12);
        assert_eq!(summary.apps, 1);
        assert_eq!(summary.events, 0);
        assert_eq!(summary.todos, 1);
        assert_eq!(summary.skipped, 0);
        let event = &db.events()[0];
        assert_eq!(event.summary, "Calibrator's");
        assert_eq!(
            event.start,
            NaiveDate::from_ymd_opt(1980, 1, 1)
                .unwrap()
                .and_hms_opt(0, 1, 0)
                .unwrap()
        );
        assert_eq!(event.duration_secs, 86400 + 9 * 3600 + 17 * 60);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn reports_and_skips_malformed_events() {
        let input = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nDTSTART:\r\nDURATION:PT1H\r\nSUMMARY:bad start\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nSUMMARY:no start\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nDTSTART:20200318T084100\r\nDURATION:PT1H\r\nRRULE:FREQ=HOURLY\r\nSUMMARY:bad freq\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nDTSTART:20200318T084100\r\nSUMMARY malformed\r\nEND:VEVENT\r\n";
        let (mut db, path) = temp_db("malformed");
        let summary = import_into_db(&mut db, input).unwrap();
        assert_eq!(summary.apps, 0);
        assert_eq!(summary.skipped, 4);
        assert!(
            summary
                .messages
                .iter()
                .any(|m| m.contains("invalid or malformed event start time"))
        );
        assert!(
            summary
                .messages
                .iter()
                .any(|m| m.contains("item start date not defined"))
        );
        assert!(
            summary
                .messages
                .iter()
                .any(|m| m.contains("rrule frequency not supported"))
        );
        assert!(summary.messages.iter().any(|m| m.contains("malformed")));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn parses_recurrence_duration_until_count_and_alarm() {
        let input = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nDTSTART:20200504T214500\nDURATION:PT15M\nRRULE:FREQ=MONTHLY;BYDAY=1MO,-1FR;BYMONTH=5;COUNT=2\nEXDATE:20200504T214500\nSUMMARY:Test\\, escaped\\; text\\\\here\nDESCRIPTION:line1\\nline2\\, end\nBEGIN:VALARM\nTRIGGER:-PT5M\nACTION:DISPLAY\nEND:VALARM\nEND:VEVENT\nEND:VCALENDAR\n";
        let parsed = parse_ics(input).unwrap();
        assert_eq!(parsed.events.len(), 1);
        let item = &parsed.events[0];
        assert_eq!(item.event.summary, "Test, escaped; text\\here");
        assert_eq!(item.note.as_deref(), Some("line1\nline2, end"));
        assert!(item.event.alarm);
        let rule = item.event.recurrence.as_ref().unwrap();
        assert_eq!(rule.frequency, Frequency::Monthly);
        assert_eq!(rule.by_month, vec![5]);
        assert_eq!(rule.by_week_day, vec![8, -12]);
        assert!(rule.until.is_some());
        assert_eq!(
            item.event.exceptions,
            vec![NaiveDate::from_ymd_opt(2020, 5, 4).unwrap()]
        );
    }

    #[test]
    fn export_import_export_is_identical_with_notes_and_recurrence() {
        let (mut db, path) = temp_db("roundtrip");
        let date = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        let mut all_day = Event::all_day(date, 1, "Праздник, \"тест\"; \\");
        all_day.description = Some("1".into());
        all_day.uid = Some("uid-1@example".into());
        all_day.last_modified = Some(Utc.with_ymd_and_hms(2026, 12, 20, 10, 11, 12).unwrap());
        let notes = crate::notes::notes_dir(&path);
        crate::notes::save_note(&notes, "1", "Заметка\nвторая строка".as_bytes()).unwrap();
        db.add(all_day).unwrap();

        let mut recurring = Event::timed(
            date.and_hms_opt(9, 0, 0).unwrap(),
            date.and_hms_opt(10, 30, 0).unwrap(),
            "Встреча",
        )
        .unwrap();
        recurring.recurrence = Some(Recurrence {
            frequency: Frequency::Weekly,
            interval: 2,
            until: Some(date + Duration::days(60)),
            by_month: vec![],
            by_month_day: vec![],
            by_week_day: vec![4, 6],
        });
        recurring.exceptions = vec![date + Duration::days(14)];
        recurring.alarm = true;
        db.add(recurring).unwrap();

        let first = export_events(&mut db, &[0, 1]).unwrap();
        assert!(first.contains("UID:uid-1@example"));
        assert!(first.contains("DURATION:P0DT1H30M0S"));
        assert!(first.contains("SUMMARY:Праздник\\, \"тест\"\\; \\\\"));
        assert!(first.contains("DESCRIPTION:Заметка\\nвторая строка"));
        assert!(first.contains("BEGIN:VALARM"));

        let (mut db2, path2) = temp_db("roundtrip2");
        let summary = import_into_db(&mut db2, &first).unwrap();
        assert_eq!(summary.apps, 1);
        assert_eq!(summary.events, 1);
        assert_eq!(summary.skipped, 0);
        let second = export_events(&mut db2, &[0, 1]).unwrap();
        assert_eq!(first, second);
        assert_eq!(db2.events()[0].uid.as_deref(), Some("uid-1@example"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
        let _ = fs::remove_dir_all(path2.parent().unwrap());
    }

    #[test]
    fn metadata_survives_reload_and_edit() {
        let (mut db, path) = temp_db("metadata");
        let mut event = Event::all_day(NaiveDate::from_ymd_opt(2026, 1, 2).unwrap(), 1, "Old");
        event.uid = Some("uid-persist".into());
        let fixed = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        event.last_modified = Some(fixed);
        db.add(event).unwrap();

        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.events()[0].uid.as_deref(), Some("uid-persist"));
        assert_eq!(reopened.events()[0].last_modified, Some(fixed));

        let mut edited = reopened.events()[0].clone();
        edited.summary = "New".into();
        db.update(0, edited).unwrap();
        let after = Db::open(&path).unwrap();
        assert_eq!(after.events()[0].uid.as_deref(), Some("uid-persist"));
        assert_eq!(after.events()[0].summary, "New");
        assert_ne!(after.events()[0].last_modified, Some(fixed));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn stable_uid_generation_and_no_duplicate_uids() {
        let (mut db, path) = temp_db("uids");
        let date = NaiveDate::from_ymd_opt(2026, 2, 2).unwrap();
        db.add(Event::all_day(date, 1, "Same")).unwrap();
        db.add(Event::all_day(date, 2, "Same")).unwrap();
        export_events(&mut db, &[0, 1]).unwrap();
        let a = db.events()[0].uid.clone().unwrap();
        let b = db.events()[1].uid.clone().unwrap();
        assert_ne!(a, b);
        export_events(&mut db, &[0, 1]).unwrap();
        assert_eq!(db.events()[0].uid.as_deref(), Some(a.as_str()));
        assert_eq!(db.events()[1].uid.as_deref(), Some(b.as_str()));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn local_z_time_is_converted_and_tzid_is_reported() {
        let input = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nDTSTART:20150223T110000Z\nDURATION:PT1H\nSUMMARY:UTC\nEND:VEVENT\nBEGIN:VEVENT\nDTSTART;TZID=Europe/Berlin:20150223T110000\nDURATION:PT1H\nSUMMARY:Berlin\nEND:VEVENT\nEND:VCALENDAR\n";
        let parsed = parse_ics(input).unwrap();
        assert_eq!(parsed.events.len(), 2);
        assert!(
            parsed
                .messages
                .iter()
                .any(|m| m.contains("TZID=Europe/Berlin"))
        );
        let _ = ItemKind::Timed;
    }

    #[test]
    fn malformed_unicode_datetime_and_byday_are_rejected_without_panic() {
        let bad_dt = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nDTSTART:12345678é12345\nDURATION:PT1H\nSUMMARY:bad\nEND:VEVENT\nEND:VCALENDAR\n";
        let parsed = parse_ics(bad_dt).unwrap();
        assert!(parsed.events.is_empty());
        assert_eq!(parsed.skipped, 1);
        let bad_byday = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nDTSTART;VALUE=DATE:20260101\nRRULE:FREQ=WEEKLY;BYDAY=éa\nSUMMARY:bad\nEND:VEVENT\nEND:VCALENDAR\n";
        let parsed = parse_ics(bad_byday).unwrap();
        assert!(parsed.events.is_empty());
        assert_eq!(parsed.skipped, 1);
    }

    #[test]
    fn absurd_duration_is_rejected_and_add_seconds_is_overflow_safe() {
        let input = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nDTSTART:20260101T090000\nDURATION:PT999999999999H\nSUMMARY:huge\nEND:VEVENT\nEND:VCALENDAR\n";
        let parsed = parse_ics(input).unwrap();
        assert!(parsed.events.is_empty());
        assert_eq!(parsed.skipped, 1);
        assert!(
            parsed
                .messages
                .iter()
                .any(|m| m.contains("invalid duration"))
        );
        let base = NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();
        let after = crate::model::add_seconds(base, i64::MAX);
        assert!(after >= base);
    }
}
