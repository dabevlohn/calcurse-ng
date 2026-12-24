use anyhow::{Context, Result, anyhow, bail};
use chrono::{NaiveDate, NaiveTime};

use crate::model::{Event, Frequency, ItemKind, Recurrence};

pub fn parse_apts(input: &str) -> Result<Vec<Event>> {
    let mut events = Vec::new();
    for (idx, line) in input.lines().enumerate() {
        if line.is_empty() {
            bail!("line {}: empty line", idx + 1);
        }
        let event = parse_line(line).with_context(|| format!("line {}", idx + 1))?;
        events.push(event);
    }
    Ok(events)
}

pub fn encode_apts(events: &[Event]) -> Result<String> {
    let mut out = String::new();
    let recurring_events = events
        .iter()
        .filter(|e| e.is_all_day() && e.recurrence.is_some());
    let recurring_appointments = events
        .iter()
        .filter(|e| !e.is_all_day() && e.recurrence.is_some());
    let plain_appointments = events
        .iter()
        .filter(|e| !e.is_all_day() && e.recurrence.is_none());
    let plain_events = events
        .iter()
        .filter(|e| e.is_all_day() && e.recurrence.is_none());

    for event in recurring_events
        .chain(recurring_appointments)
        .chain(plain_appointments)
        .chain(plain_events)
    {
        event.validate()?;
        out.push_str(&encode_line(event)?);
        out.push('\n');
    }
    Ok(out)
}

fn parse_line(line: &str) -> Result<Event> {
    let mut p = Parser::new(line);
    p.skip_ws();
    let start_date = p.parse_date()?;
    p.skip_ws();

    let (kind, start, duration_secs, timed) = if p.peek() == Some('@') {
        p.bump();
        p.skip_ws();
        let start_time = p.parse_time()?;
        p.skip_ws();
        p.expect_str("->")?;
        p.skip_ws();
        let end_date = p.parse_date()?;
        p.skip_ws();
        p.expect_char('@')?;
        p.skip_ws();
        let end_time = p.parse_time()?;
        let start = start_date.and_time(start_time);
        let end = end_date.and_time(end_time);
        if end < start {
            bail!("appointment ends before it starts");
        }
        let duration = crate::model::duration_between(start, end);
        if duration < 0 {
            bail!("appointment ends before it starts");
        }
        (ItemKind::Timed, start, duration, true)
    } else if p.peek() == Some('[') {
        p.bump();
        p.skip_ws();
        let id = p.parse_i64()?;
        p.skip_ws();
        p.expect_char(']')?;
        p.skip_ws();
        let start = start_date.and_hms_opt(0, 0, 0).expect("midnight is valid");
        (ItemKind::AllDay { id }, start, 86_400, false)
    } else {
        bail!("expected '@' for an appointment or '[' for an event");
    };
    p.skip_ws();

    let (recurrence, exceptions) = if p.peek() == Some('{') {
        let (rule, exceptions) = p.parse_recurrence()?;
        p.skip_ws();
        (Some(rule), exceptions)
    } else {
        (None, Vec::new())
    };

    let description = if p.peek() == Some('>') {
        p.bump();
        let note = p.take_until(' ');
        if note.is_empty() {
            bail!("empty note reference");
        }
        if p.peek() == Some(' ') {
            p.bump();
        }
        Some(note.to_string())
    } else {
        None
    };

    let (alarm, summary) = if timed {
        let state = p
            .bump()
            .ok_or_else(|| anyhow!("missing appointment state"))?;
        let alarm = match state {
            '!' => true,
            '|' => false,
            _ => bail!("invalid appointment state {state:?}"),
        };
        (alarm, p.rest().to_string())
    } else {
        (false, p.rest().to_string())
    };

    let event = Event {
        kind,
        start,
        duration_secs,
        summary,
        description,
        uid: None,
        last_modified: None,
        alarm,
        recurrence,
        exceptions,
    };
    event.validate()?;
    Ok(event)
}

fn encode_line(event: &Event) -> Result<String> {
    let mut s = String::new();
    match event.kind {
        ItemKind::Timed => {
            let end = event.end_on_start();
            s.push_str(&format!(
                "{} @ {} -> {} @ {}",
                fmt_date(event.start.date()),
                fmt_time(event.start.time()),
                fmt_date(end.date()),
                fmt_time(end.time())
            ));
            if let Some(rule) = &event.recurrence {
                s.push(' ');
                s.push_str(&encode_recurrence(rule, &event.exceptions));
                s.push(' ');
            }
            if let Some(note) = &event.description {
                // calcurse writes recurring notes after the mandatory space
                // following '}', while plain notes directly follow the time.
                if event.recurrence.is_none() {
                    s.push('>');
                    s.push_str(note);
                    s.push(' ');
                } else {
                    s.push('>');
                    s.push_str(note);
                    s.push(' ');
                }
            }
            s.push(if event.alarm { '!' } else { '|' });
            s.push_str(&event.summary);
        }
        ItemKind::AllDay { id } => {
            s.push_str(&format!("{} [{}] ", fmt_date(event.start.date()), id));
            if let Some(rule) = &event.recurrence {
                s.push_str(&encode_recurrence(rule, &event.exceptions));
                s.push(' ');
            }
            if let Some(note) = &event.description {
                s.push('>');
                s.push_str(note);
                s.push(' ');
            }
            s.push_str(&event.summary);
        }
    }
    if s.contains('\n') || s.contains('\r') {
        bail!("encoded item contains a line break");
    }
    Ok(s)
}

fn fmt_date(date: NaiveDate) -> String {
    use chrono::Datelike;
    format!("{:02}/{:02}/{:04}", date.month(), date.day(), date.year())
}

fn fmt_time(time: NaiveTime) -> String {
    use chrono::Timelike;
    format!("{:02}:{:02}", time.hour(), time.minute())
}

fn encode_recurrence(rule: &Recurrence, exceptions: &[NaiveDate]) -> String {
    let mut s = String::from("{");
    s.push_str(&rule.interval.to_string());
    s.push(match rule.frequency {
        Frequency::Daily => 'D',
        Frequency::Weekly => 'W',
        Frequency::Monthly => 'M',
        Frequency::Yearly => 'Y',
    });
    if let Some(until) = rule.until {
        s.push_str(" -> ");
        s.push_str(&fmt_date(until));
    }
    for value in &rule.by_month_day {
        s.push_str(&format!(" d{value}"));
    }
    for value in &rule.by_week_day {
        s.push_str(&format!(" w{value}"));
    }
    for value in &rule.by_month {
        s.push_str(&format!(" m{value}"));
    }
    for date in exceptions {
        s.push_str(&format!(" !{}", fmt_date(*date)));
    }
    s.push('}');
    s
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
    }

    fn expect_char(&mut self, expected: char) -> Result<()> {
        match self.bump() {
            Some(c) if c == expected => Ok(()),
            Some(c) => bail!("expected {expected:?}, found {c:?}"),
            None => bail!("expected {expected:?}, found end of line"),
        }
    }

    fn expect_str(&mut self, expected: &str) -> Result<()> {
        if self.rest().starts_with(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            bail!("expected {expected:?}");
        }
    }

    fn take_until(&mut self, delimiter: char) -> &'a str {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c == delimiter {
                break;
            }
            self.bump();
        }
        &self.input[start..self.pos]
    }

    fn parse_i64(&mut self) -> Result<i64> {
        let start = self.pos;
        if matches!(self.peek(), Some('+') | Some('-')) {
            self.bump();
        }
        let digits_start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
        }
        if self.pos == digits_start {
            self.pos = start;
            bail!("expected an integer");
        }
        self.input[start..self.pos]
            .parse::<i64>()
            .map_err(|e| anyhow!("invalid integer: {e}"))
    }

    fn parse_date(&mut self) -> Result<NaiveDate> {
        let month = self.parse_i64()?;
        self.skip_ws();
        self.expect_char('/')?;
        self.skip_ws();
        let day = self.parse_i64()?;
        self.skip_ws();
        self.expect_char('/')?;
        self.skip_ws();
        let year = self.parse_i64()?;
        let month = u32::try_from(month).ok();
        let day = u32::try_from(day).ok();
        let year = i32::try_from(year).ok();
        match (year, month, day) {
            (Some(y), Some(m), Some(d)) => {
                NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| anyhow!("invalid date"))
            }
            _ => bail!("date out of range"),
        }
    }

    fn parse_time(&mut self) -> Result<NaiveTime> {
        let hour = self.parse_i64()?;
        self.skip_ws();
        self.expect_char(':')?;
        self.skip_ws();
        let minute = self.parse_i64()?;
        let hour = u32::try_from(hour).ok().filter(|h| *h < 24);
        let minute = u32::try_from(minute).ok().filter(|m| *m < 60);
        match (hour, minute) {
            (Some(h), Some(m)) => {
                NaiveTime::from_hms_opt(h, m, 0).ok_or_else(|| anyhow!("invalid time"))
            }
            _ => bail!("invalid time"),
        }
    }

    fn parse_recurrence(&mut self) -> Result<(Recurrence, Vec<NaiveDate>)> {
        self.expect_char('{')?;
        let start = self.pos;
        let Some(rel_end) = self.rest().find('}') else {
            bail!("unterminated recurrence rule");
        };
        let content = &self.input[start..start + rel_end];
        self.pos = start + rel_end + 1;
        parse_recurrence_content(content)
    }
}

fn parse_recurrence_content(content: &str) -> Result<(Recurrence, Vec<NaiveDate>)> {
    let tokens: Vec<&str> = content.split_whitespace().collect();
    let first = tokens
        .first()
        .ok_or_else(|| anyhow!("empty recurrence rule"))?;
    let split_at = first
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| anyhow!("missing recurrence frequency"))?;
    if split_at == 0 {
        bail!("missing recurrence interval");
    }
    let interval: u32 = first[..split_at]
        .parse()
        .map_err(|_| anyhow!("invalid recurrence interval"))?;
    if interval == 0 {
        bail!("recurrence interval must be positive");
    }
    let frequency = match first[split_at..].chars().next() {
        Some('D') if first.len() == split_at + 1 => Frequency::Daily,
        Some('W') if first.len() == split_at + 1 => Frequency::Weekly,
        Some('M') if first.len() == split_at + 1 => Frequency::Monthly,
        Some('Y') if first.len() == split_at + 1 => Frequency::Yearly,
        _ => bail!("invalid recurrence frequency"),
    };

    let mut rule = Recurrence {
        frequency,
        interval,
        until: None,
        by_month: Vec::new(),
        by_month_day: Vec::new(),
        by_week_day: Vec::new(),
    };
    let mut exceptions = Vec::new();
    let mut idx = 1;
    let mut saw_lists = false;

    while idx < tokens.len() {
        let token = tokens[idx];
        if token == "->" || token.starts_with("->") {
            if rule.until.is_some() {
                bail!("duplicate recurrence until date");
            }
            let date_token = if token == "->" {
                idx += 1;
                *tokens
                    .get(idx)
                    .ok_or_else(|| anyhow!("missing until date"))?
            } else {
                &token[2..]
            };
            rule.until = Some(parse_token_date(date_token)?);
            idx += 1;
            continue;
        }
        if token.starts_with('!') {
            saw_lists = true;
            exceptions.push(parse_token_date(&token[1..])?);
            idx += 1;
            continue;
        }
        if token.len() >= 2 {
            let prefix = token.as_bytes()[0];
            if matches!(prefix, b'd' | b'w' | b'm') {
                saw_lists = true;
                let value: i64 = token[1..]
                    .parse()
                    .with_context(|| format!("invalid recurrence item {token:?}"))?;
                match prefix {
                    b'd' => {
                        if value == 0 || !(-31..=31).contains(&value) {
                            bail!("invalid bymonthday value {value}");
                        }
                        if frequency == Frequency::Weekly {
                            bail!("bymonthday is illegal with weekly recurrence");
                        }
                        rule.by_month_day.push(value as i32);
                    }
                    b'w' => {
                        if !(-371..=371).contains(&value) || value.rem_euclid(7) > 6 {
                            bail!("invalid byweekday value {value}");
                        }
                        rule.by_week_day.push(value as i32);
                    }
                    b'm' => {
                        if !(1..=12).contains(&value) {
                            bail!("invalid bymonth value {value}");
                        }
                        rule.by_month.push(value as u32);
                    }
                    _ => unreachable!(),
                }
                idx += 1;
                continue;
            }
        }
        if token.starts_with('-') && saw_lists {
            bail!("unexpected recurrence token {token:?}");
        }
        bail!("unknown recurrence token {token:?}");
    }

    Ok((rule, exceptions))
}

fn parse_token_date(token: &str) -> Result<NaiveDate> {
    let mut p = Parser::new(token);
    let date = p.parse_date()?;
    if p.peek().is_some() {
        bail!("trailing characters in date {token:?}");
    }
    Ok(date)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Frequency;

    fn roundtrip(text: &str) -> Vec<Event> {
        let events = parse_apts(text).expect("parse input");
        let encoded = encode_apts(&events).expect("encode events");
        let reparsed = parse_apts(&encoded).expect("reparse output");
        let encoded_again = encode_apts(&reparsed).expect("re-encode output");
        assert_eq!(encoded, encoded_again);
        reparsed
    }

    #[test]
    fn round_trips_three_sample_lines() {
        let text = "\
02/23/2013 @ 10:00 -> 02/23/2013 @ 12:00 |Appointment
02/23/2013 @ 10:00 -> 02/23/2013 @ 12:00 {1W} !Weekly
12/31/2013 [7] >deadbeef New Year
";
        let events = roundtrip(text);
        assert_eq!(events.len(), 3);
        let appointment = events.iter().find(|e| e.summary == "Appointment").unwrap();
        assert!(!appointment.alarm);
        let weekly = events.iter().find(|e| e.summary == "Weekly").unwrap();
        assert!(weekly.alarm);
        assert_eq!(
            weekly.recurrence.as_ref().unwrap().frequency,
            Frequency::Weekly
        );
        let new_year = events.iter().find(|e| e.summary == "New Year").unwrap();
        assert_eq!(new_year.description.as_deref(), Some("deadbeef"));
        assert_eq!(new_year.kind, ItemKind::AllDay { id: 7 });
        assert_eq!(new_year.start_date().to_string(), "2013-12-31");
    }

    #[test]
    fn round_trips_full_recurrence_tail() {
        let text = "09/07/1997 @ 09:00 -> 09/07/1997 @ 10:30 {2M -> 05/31/1998 d2 d-1 w7 w-7 m3 m5 !12/01/1997 !01/02/1998} >note1 !Description\n";
        let events = roundtrip(text);
        let event = &events[0];
        let rule = event.recurrence.as_ref().unwrap();
        assert_eq!(rule.interval, 2);
        assert_eq!(rule.frequency, Frequency::Monthly);
        assert_eq!(rule.until.unwrap().to_string(), "1998-05-31");
        assert_eq!(rule.by_month_day, vec![2, -1]);
        assert_eq!(rule.by_week_day, vec![7, -7]);
        assert_eq!(rule.by_month, vec![3, 5]);
        assert_eq!(
            event.exceptions,
            vec![
                NaiveDate::from_ymd_opt(1997, 12, 1).unwrap(),
                NaiveDate::from_ymd_opt(1998, 1, 2).unwrap()
            ]
        );
        assert_eq!(event.description.as_deref(), Some("note1"));
    }

    #[test]
    fn accepts_spaces_used_by_calcurse_input_files() {
        let input = "02/23/2013 @ 10:00 -> 02/23/2013 @ 12:00 >deadbeef |Appointment\n";
        let event = &parse_apts(input).unwrap()[0];
        assert_eq!(event.description.as_deref(), Some("deadbeef"));
        assert_eq!(event.summary, "Appointment");
    }

    #[test]
    fn rejects_bad_dates_and_unknown_syntax() {
        assert!(parse_apts("02/29/2013 @ 10:00 -> 02/29/2013 @ 11:00 |Bad\n").is_err());
        assert!(parse_apts("02/23/2013 @ 25:00 -> 02/23/2013 @ 12:00 |Bad\n").is_err());
        assert!(parse_apts("02/23/2013 @ 10:00 -> 02/23/2013 @ 09:00 |Bad\n").is_err());
        assert!(parse_apts("02/23/2013 [1] >\n").is_err());
        assert!(parse_apts("02/23/2013 [1] {1W d2} bad\n").is_err());
        assert!(parse_apts("\n").is_err());
    }

    #[test]
    fn writes_calcurse_canonical_order() {
        let text = "\
03/01/2020 [2] Plain event
03/01/2020 @ 10:00 -> 03/01/2020 @ 11:00 |Plain appointment
03/01/2020 [1] {1W} Recurring event
03/01/2020 @ 10:00 -> 03/01/2020 @ 11:00 {1D} |Recurring appointment
";
        let encoded = encode_apts(&parse_apts(text).unwrap()).unwrap();
        let lines: Vec<&str> = encoded.lines().collect();
        assert!(lines[0].contains("Recurring event"));
        assert!(lines[1].contains("Recurring appointment"));
        assert!(lines[2].contains("Plain appointment"));
        assert!(lines[3].contains("Plain event"));
    }
}
