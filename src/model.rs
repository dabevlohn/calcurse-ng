use anyhow::{Result, bail};
use chrono::{
    DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Timed,
    AllDay { id: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frequency {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recurrence {
    pub frequency: Frequency,
    pub interval: u32,
    pub until: Option<NaiveDate>,
    pub by_month: Vec<u32>,
    pub by_month_day: Vec<i32>,
    /// Native calcurse encoding: `sign * (weekday + 7 * ordinal)`.
    /// Weekdays use Sunday = 0, matching `tm_wday`.
    pub by_week_day: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub kind: ItemKind,
    pub start: NaiveDateTime,
    /// Elapsed duration for timed items. For all-day items this is 86400 and
    /// calendar arithmetic is used instead.
    pub duration_secs: i64,
    pub summary: String,
    /// Calcurse note reference (`>token` in apts), not the note contents.
    pub description: Option<String>,
    pub uid: Option<String>,
    pub last_modified: Option<DateTime<Utc>>,
    pub alarm: bool,
    pub recurrence: Option<Recurrence>,
    pub exceptions: Vec<NaiveDate>,
}

pub fn local_epoch(naive: NaiveDateTime) -> Option<DateTime<Local>> {
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => Some(dt),
        chrono::LocalResult::Ambiguous(a, b) => Some(a.min(b)),
        chrono::LocalResult::None => None,
    }
}

pub fn duration_between(start: NaiveDateTime, end: NaiveDateTime) -> i64 {
    match (local_epoch(start), local_epoch(end)) {
        (Some(a), Some(b)) => (b - a).num_seconds(),
        _ => (end - start).num_seconds(),
    }
}

pub fn add_seconds(start: NaiveDateTime, seconds: i64) -> NaiveDateTime {
    let Some(delta) = Duration::try_seconds(seconds) else {
        return start;
    };
    let Some(epoch) = local_epoch(start) else {
        return start.checked_add_signed(delta).unwrap_or(start);
    };
    let Some(target) = epoch.checked_add_signed(delta) else {
        return start.checked_add_signed(delta).unwrap_or(start);
    };
    match Local.timestamp_opt(target.timestamp(), 0) {
        chrono::LocalResult::Single(dt) => dt.naive_local(),
        chrono::LocalResult::Ambiguous(a, b) => a.naive_local().min(b.naive_local()),
        chrono::LocalResult::None => start.checked_add_signed(delta).unwrap_or(start),
    }
}

impl Event {
    pub fn timed(
        start: NaiveDateTime,
        end: NaiveDateTime,
        summary: impl Into<String>,
    ) -> Result<Self> {
        let duration_secs = duration_between(start, end);
        if duration_secs < 0 {
            bail!("appointment ends before it starts");
        }
        Ok(Self::timed_with_duration(start, duration_secs, summary))
    }

    pub fn timed_with_duration(
        start: NaiveDateTime,
        duration_secs: i64,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            kind: ItemKind::Timed,
            start,
            duration_secs: duration_secs.max(0),
            summary: summary.into(),
            description: None,
            uid: None,
            last_modified: None,
            alarm: false,
            recurrence: None,
            exceptions: Vec::new(),
        }
    }

    pub fn all_day(date: NaiveDate, id: i64, summary: impl Into<String>) -> Self {
        Self {
            kind: ItemKind::AllDay { id },
            start: date.and_hms_opt(0, 0, 0).expect("midnight is valid"),
            duration_secs: 86_400,
            summary: summary.into(),
            description: None,
            uid: None,
            last_modified: None,
            alarm: false,
            recurrence: None,
            exceptions: Vec::new(),
        }
    }

    pub fn is_all_day(&self) -> bool {
        matches!(self.kind, ItemKind::AllDay { .. })
    }

    pub fn start_date(&self) -> NaiveDate {
        self.start.date()
    }

    pub fn end_on_start(&self) -> NaiveDateTime {
        if self.is_all_day() {
            (self.start.date() + Duration::days(1))
                .and_hms_opt(0, 0, 0)
                .expect("midnight is valid")
        } else {
            add_seconds(self.start, self.duration_secs)
        }
    }

    pub fn occurrence_start(&self, date: NaiveDate) -> NaiveDateTime {
        if self.is_all_day() {
            date.and_hms_opt(0, 0, 0).expect("midnight is valid")
        } else {
            date.and_time(self.start.time())
        }
    }

    pub fn occurrence_end(&self, date: NaiveDate) -> NaiveDateTime {
        if self.is_all_day() {
            (date + Duration::days(1))
                .and_hms_opt(0, 0, 0)
                .expect("midnight is valid")
        } else {
            add_seconds(self.occurrence_start(date), self.duration_secs)
        }
    }

    /// A conservative number of calendar days an occurrence can touch.
    pub fn span_days(&self) -> i64 {
        if self.is_all_day() {
            1
        } else {
            self.duration_secs.div_euclid(86_400) + 2
        }
    }

    pub fn occurs_on(&self, date: NaiveDate) -> bool {
        if date < self.start_date() || self.exceptions.contains(&date) {
            return false;
        }
        match &self.recurrence {
            Some(rule) => rule.matches(self.start_date(), date),
            None => date == self.start_date(),
        }
    }

    pub fn until_date(&self) -> Option<NaiveDate> {
        self.recurrence.as_ref().and_then(|r| r.until)
    }

    pub fn validate(&self) -> Result<()> {
        if self.summary.contains(['\n', '\r']) {
            bail!("summary contains a line break");
        }
        if self.is_all_day() {
            if self.start.time() != NaiveTime::MIN {
                bail!("all-day event does not start at midnight");
            }
        } else if self.duration_secs < 0 {
            bail!("negative duration");
        }
        if let Some(note) = &self.description
            && (note.is_empty() || note.chars().any(|c| c.is_whitespace() || c == '>'))
        {
            bail!("invalid note reference");
        }
        if let Some(rule) = &self.recurrence
            && rule.interval == 0
        {
            bail!("recurrence interval must be positive");
        }
        Ok(())
    }
}

impl Recurrence {
    pub fn matches(&self, anchor: NaiveDate, date: NaiveDate) -> bool {
        if date < anchor || self.until.is_some_and(|u| date > u) {
            return false;
        }
        if self.interval == 0 {
            return false;
        }
        match self.frequency {
            Frequency::Daily => self.matches_daily(anchor, date),
            Frequency::Weekly => self.matches_weekly(anchor, date),
            Frequency::Monthly => self.matches_monthly(anchor, date),
            Frequency::Yearly => self.matches_yearly(anchor, date),
        }
    }

    fn month_allowed(&self, date: NaiveDate) -> bool {
        use chrono::Datelike;
        self.by_month.is_empty() || self.by_month.contains(&date.month())
    }

    fn month_day_allowed(&self, date: NaiveDate) -> bool {
        if self.by_month_day.is_empty() {
            return true;
        }
        let dim = days_in_month(date);
        self.by_month_day
            .iter()
            .any(|&md| md == date.day() as i32 || md == date.day() as i32 - dim as i32 - 1)
    }

    fn day_allowed(&self, date: NaiveDate) -> bool {
        if self.by_week_day.is_empty() {
            return true;
        }
        let wd = weekday_sun(date);
        self.by_week_day.iter().any(|v| v.rem_euclid(7) == wd)
    }

    fn matches_daily(&self, anchor: NaiveDate, date: NaiveDate) -> bool {
        let days = (date - anchor).num_days();
        days >= 0
            && days % self.interval as i64 == 0
            && self.month_allowed(date)
            && self.month_day_allowed(date)
            && self.day_allowed(date)
    }

    fn matches_weekly(&self, anchor: NaiveDate, date: NaiveDate) -> bool {
        let anchor_week = monday_of(anchor);
        let date_week = monday_of(date);
        let weeks = (date_week - anchor_week).num_days() / 7;
        if weeks < 0 || weeks % self.interval as i64 != 0 {
            return false;
        }
        let weekday_ok = if self.by_week_day.is_empty() {
            weekday_sun(date) == weekday_sun(anchor)
        } else {
            self.day_allowed(date)
        };
        weekday_ok && self.month_allowed(date) && self.month_day_allowed(date)
    }

    fn matches_monthly(&self, anchor: NaiveDate, date: NaiveDate) -> bool {
        use chrono::Datelike;
        let months = month_index(date) - month_index(anchor);
        if months < 0 || months % self.interval as i64 != 0 || !self.month_allowed(date) {
            return false;
        }
        if self.by_month_day.is_empty() && self.by_week_day.is_empty() {
            return date.day() == anchor.day();
        }
        self.month_day_allowed(date) && self.by_day_in_month_allowed(date)
    }

    fn matches_yearly(&self, anchor: NaiveDate, date: NaiveDate) -> bool {
        use chrono::Datelike;
        let years = (date.year() - anchor.year()) as i64;
        if years < 0 || years % self.interval as i64 != 0 {
            return false;
        }
        if !self.month_allowed(date) {
            return false;
        }
        let has_byday = !self.by_week_day.is_empty();
        let has_bymonthday = !self.by_month_day.is_empty();

        if self.by_month.is_empty() {
            if has_byday {
                // BYDAY without BYMONTH expands over the whole year.
            } else if has_bymonthday {
                if date.month() != anchor.month() {
                    return false;
                }
            } else if date.month() != anchor.month() {
                return false;
            }
        }

        if !has_byday && !has_bymonthday {
            return date.day() == anchor.day() && date.month() == anchor.month();
        }
        if !self.month_day_allowed(date) {
            return false;
        }
        if !has_byday {
            return true;
        }
        if self.by_month.is_empty() {
            self.by_day_in_year_allowed(date)
        } else {
            self.by_day_in_month_allowed(date)
        }
    }

    fn by_day_in_month_allowed(&self, date: NaiveDate) -> bool {
        use chrono::Datelike;
        if self.by_week_day.is_empty() {
            return true;
        }
        let wd = weekday_sun(date);
        let dim = days_in_month(date) as i32;
        let day = date.day() as i32;
        self.by_week_day.iter().any(|&v| {
            if v.rem_euclid(7) != wd {
                return false;
            }
            let abs = v.unsigned_abs() as i32;
            let order = abs / 7;
            if order == 0 {
                return true;
            }
            let pos = (day - 1) / 7 + 1;
            let from_end = (dim - day) / 7 + 1;
            if v > 0 {
                order == pos
            } else {
                order == from_end
            }
        })
    }

    fn by_day_in_year_allowed(&self, date: NaiveDate) -> bool {
        use chrono::Datelike;
        let wd = weekday_sun(date);
        let yday0 = date.ordinal0() as i32;
        let diy = if date.leap_year() { 366 } else { 365 };
        self.by_week_day.iter().any(|&v| {
            if v.rem_euclid(7) != wd {
                return false;
            }
            let abs = v.unsigned_abs() as i32;
            let order = abs / 7;
            if order == 0 {
                return true;
            }
            let pos = yday0 / 7 + 1;
            let from_end = (diy - 1 - yday0) / 7 + 1;
            if v > 0 {
                order == pos
            } else {
                order == from_end
            }
        })
    }
}

pub fn weekday_sun(date: NaiveDate) -> i32 {
    use chrono::Datelike;
    date.weekday().num_days_from_sunday() as i32
}

fn monday_of(date: NaiveDate) -> NaiveDate {
    use chrono::Datelike;
    date - Duration::days(date.weekday().num_days_from_monday() as i64)
}

fn month_index(date: NaiveDate) -> i64 {
    use chrono::Datelike;
    date.year() as i64 * 12 + (date.month0() as i64)
}

pub fn days_in_month(date: NaiveDate) -> u32 {
    use chrono::Datelike;
    let (y, m) = (date.year(), date.month());
    let next = if m == 12 {
        NaiveDate::from_ymd_opt(y + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(y, m + 1, 1)
    };
    next.map(|n| (n - NaiveDate::from_ymd_opt(y, m, 1).unwrap()).num_days() as u32)
        .unwrap_or(31)
}
