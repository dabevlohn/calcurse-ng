use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use chrono::{Duration, NaiveDate, NaiveDateTime};

use crate::apts::{encode_apts, parse_apts};
use crate::model::{Event, ItemKind};
use crate::recurrence::occurrence_dates;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub event_index: usize,
    pub occurrence_date: NaiveDate,
    pub start: NaiveDateTime,
    /// Exclusive end for all-day events.
    pub end: NaiveDateTime,
}

#[derive(Debug, Clone)]
pub struct Db {
    path: PathBuf,
    events: Vec<Event>,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl Db {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut events = match fs::read_to_string(&path) {
            Ok(text) => {
                parse_apts(&text).with_context(|| format!("could not parse {}", path.display()))?
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                return Err(err).with_context(|| format!("could not read {}", path.display()));
            }
        };
        crate::meta::load(&path, &mut events)?;
        Ok(Self { path, events })
    }

    pub fn default_path() -> Result<PathBuf> {
        let data = dirs::data_local_dir()
            .or_else(dirs::data_dir)
            .context("could not determine the user data directory")?;
        Ok(data.join("rcal").join("apts"))
    }

    pub fn open_default() -> Result<Self> {
        Self::open(Self::default_path()?)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn event(&self, index: usize) -> Option<&Event> {
        self.events.get(index)
    }

    pub fn next_event_id(&self) -> i64 {
        self.events
            .iter()
            .filter_map(|event| match event.kind {
                ItemKind::AllDay { id } => Some(id),
                ItemKind::Timed => None,
            })
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1)
    }

    pub fn add(&mut self, event: Event) -> Result<usize> {
        event.validate()?;
        let mut candidate = self.events.clone();
        candidate.push(event);
        let index = candidate.len() - 1;
        self.commit(candidate)?;
        Ok(index)
    }

    pub fn add_timed(
        &mut self,
        start: NaiveDateTime,
        end: NaiveDateTime,
        summary: impl Into<String>,
    ) -> Result<usize> {
        self.add(Event::timed(start, end, summary)?)
    }

    pub fn add_all_day(&mut self, date: NaiveDate, summary: impl Into<String>) -> Result<usize> {
        let id = self.next_event_id();
        self.add(Event::all_day(date, id, summary))
    }

    pub fn update(&mut self, index: usize, mut event: Event) -> Result<()> {
        event.validate()?;
        if index >= self.events.len() {
            bail!("item index {index} is out of range");
        }
        let old = &self.events[index];
        if event.uid.is_none() {
            event.uid = old.uid.clone();
        }
        let changed = crate::meta::fingerprint(old) != crate::meta::fingerprint(&event);
        if changed {
            event.last_modified = Some(chrono::Utc::now());
        } else if event.last_modified.is_none() {
            event.last_modified = old.last_modified;
        }
        let mut candidate = self.events.clone();
        candidate[index] = event;
        self.commit(candidate)
    }

    /// Replace an event together with explicitly supplied metadata (used by sync).
    pub fn replace_with_metadata(&mut self, index: usize, event: Event) -> Result<()> {
        event.validate()?;
        if index >= self.events.len() {
            bail!("item index {index} is out of range");
        }
        let mut candidate = self.events.clone();
        candidate[index] = event;
        self.commit(candidate)
    }

    /// Ensure the selected events have stable UIDs and persist them.
    pub fn ensure_uids(&mut self, indices: &[usize]) -> Result<()> {
        let missing: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&index| {
                self.events
                    .get(index)
                    .is_some_and(|event| event.uid.is_none())
            })
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let mut candidate = self.events.clone();
        let mut changed = false;
        let mut used: HashSet<String> = candidate.iter().filter_map(|e| e.uid.clone()).collect();
        for index in missing {
            let Some(event) = candidate.get(index) else {
                continue;
            };
            if event.uid.is_some() {
                continue;
            }
            let base = crate::meta::fingerprint(event);
            let mut n = 0u64;
            let uid = loop {
                let uid = format!("rcal-{}-{}@rcal", crate::ics::stable_hash(&base), n);
                if !used.contains(&uid) {
                    break uid;
                }
                n += 1;
            };
            used.insert(uid.clone());
            if let Some(event) = candidate.get_mut(index) {
                event.uid = Some(uid);
                changed = true;
            }
        }
        if changed {
            self.commit(candidate)?;
        }
        Ok(())
    }

    pub fn remove(&mut self, index: usize) -> Result<Event> {
        if index >= self.events.len() {
            bail!("item index {index} is out of range");
        }
        let mut candidate = self.events.clone();
        let removed = candidate.remove(index);
        self.commit(candidate)?;
        Ok(removed)
    }

    pub fn replace_all(&mut self, events: Vec<Event>) -> Result<()> {
        for event in &events {
            event.validate()?;
        }
        self.commit(events)
    }

    fn commit(&mut self, candidate: Vec<Event>) -> Result<()> {
        write_atomic(&self.path, &encode_apts(&candidate)?)?;
        crate::meta::save(&self.path, &candidate)?;
        self.events = candidate;
        Ok(())
    }

    pub fn occurrences_between(&self, from: NaiveDate, to: NaiveDate) -> Vec<Occurrence> {
        if from > to {
            return Vec::new();
        }
        let range_start = from.and_hms_opt(0, 0, 0).expect("midnight is valid");
        let range_end = (to + Duration::days(1))
            .and_hms_opt(0, 0, 0)
            .expect("midnight is valid");
        let mut result = Vec::new();
        for (event_index, event) in self.events.iter().enumerate() {
            for occurrence_date in occurrence_dates(event, from, to) {
                let start = event.occurrence_start(occurrence_date);
                let end = event.occurrence_end(occurrence_date);
                let intersects = if start == end {
                    start >= range_start && start < range_end
                } else {
                    start < range_end && end > range_start
                };
                if intersects {
                    result.push(Occurrence {
                        event_index,
                        occurrence_date,
                        start,
                        end,
                    });
                }
            }
        }
        result.sort_by(|a, b| {
            let (ea, eb) = (&self.events[a.event_index], &self.events[b.event_index]);
            (
                a.start.date(),
                ea.is_all_day(),
                a.start,
                &ea.summary,
                a.event_index,
            )
                .cmp(&(
                    b.start.date(),
                    eb.is_all_day(),
                    b.start,
                    &eb.summary,
                    b.event_index,
                ))
        });
        result
    }

    pub fn occurrences_on_day(&self, date: NaiveDate) -> Vec<Occurrence> {
        let mut result = self.occurrences_between(date, date);
        result.sort_by(|a, b| {
            let ea = &self.events[a.event_index];
            let eb = &self.events[b.event_index];
            (
                !ea.is_all_day(),
                a.start,
                &ea.summary,
                a.event_index,
                a.occurrence_date,
            )
                .cmp(&(
                    !eb.is_all_day(),
                    b.start,
                    &eb.summary,
                    b.event_index,
                    b.occurrence_date,
                ))
        });
        result
    }
}

pub(crate) fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("could not create data directory {}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("data path has no file name")?;
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));

    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp_path)
            .with_context(|| format!("could not create temporary file {}", temp_path.display()))?;
        file.write_all(contents.as_bytes())
            .context("could not write temporary data file")?;
        file.sync_all()
            .context("could not sync temporary data file")?;
        fs::rename(&temp_path, path)
            .with_context(|| format!("could not replace {}", path.display()))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rcal-test-{}-{}-{}",
            name,
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("apts")
    }

    fn dt(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 0)
            .unwrap()
    }

    #[test]
    fn missing_file_is_empty_and_crud_is_persistent() {
        let path = temp_path("crud");
        let mut db = Db::open(&path).unwrap();
        assert!(db.events().is_empty());
        let idx = db
            .add(Event::timed(dt(2026, 12, 24, 10, 0), dt(2026, 12, 24, 11, 0), "One").unwrap())
            .unwrap();
        assert_eq!(idx, 0);
        let all_day = db
            .add_all_day(NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(), "Two")
            .unwrap();
        assert_eq!(all_day, 1);
        assert_eq!(db.events()[1].kind, ItemKind::AllDay { id: 1 });

        let mut edited = db.events()[0].clone();
        edited.summary = "One edited".into();
        db.update(0, edited.clone()).unwrap();
        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.events(), db.events());
        assert_eq!(reopened.events()[0], db.events()[0]);
        assert!(db.events()[0].last_modified.is_some());

        db.remove(0).unwrap();
        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.events().len(), 1);
        assert_eq!(reopened.events()[0].summary, "Two");
    }

    #[test]
    fn write_atomic_creates_private_data_files() {
        let path = temp_path("private-data");
        write_atomic(&path, "data").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "data");
    }

    #[test]
    fn failed_save_keeps_old_state_and_file() {
        let path = temp_path("failure");
        let mut db = Db::open(&path).unwrap();
        db.add(Event::all_day(
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            1,
            "Old",
        ))
        .unwrap();
        let before = db.events().to_vec();
        let bad_path = path.parent().unwrap().join("as_directory");
        fs::create_dir(&bad_path).unwrap();
        let mut broken = Db {
            path: bad_path,
            events: before.clone(),
        };
        let err = broken.add(Event::all_day(
            NaiveDate::from_ymd_opt(2026, 1, 2).unwrap(),
            2,
            "New",
        ));
        assert!(err.is_err());
        assert_eq!(broken.events(), before.as_slice());
        assert_eq!(Db::open(&path).unwrap().events(), before.as_slice());
    }

    #[test]
    fn expands_daily_interval_until_and_exceptions() {
        let path = temp_path("daily");
        let mut db = Db::open(&path).unwrap();
        let mut event = Event::timed(dt(2026, 1, 1, 9, 0), dt(2026, 1, 1, 10, 0), "Daily").unwrap();
        event.recurrence = Some(crate::model::Recurrence {
            frequency: crate::model::Frequency::Daily,
            interval: 2,
            until: Some(NaiveDate::from_ymd_opt(2026, 1, 10).unwrap()),
            by_month: vec![],
            by_month_day: vec![],
            by_week_day: vec![],
        });
        event.exceptions = vec![NaiveDate::from_ymd_opt(2026, 1, 5).unwrap()];
        db.add(event).unwrap();
        let occ = db.occurrences_between(
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
        );
        let dates: Vec<String> = occ.iter().map(|o| o.start.date().to_string()).collect();
        assert_eq!(
            dates,
            vec!["2026-01-01", "2026-01-03", "2026-01-07", "2026-01-09"]
        );
    }

    #[test]
    fn expands_weekly_by_day_lists() {
        let path = temp_path("weekly");
        let mut db = Db::open(&path).unwrap();
        let mut event =
            Event::timed(dt(1997, 9, 2, 9, 0), dt(1997, 9, 2, 10, 0), "Weekly").unwrap();
        event.recurrence = Some(crate::model::Recurrence {
            frequency: crate::model::Frequency::Weekly,
            interval: 1,
            until: Some(NaiveDate::from_ymd_opt(1997, 10, 2).unwrap()),
            by_month: vec![],
            by_month_day: vec![],
            by_week_day: vec![2, 4],
        });
        db.add(event).unwrap();
        let occ = db.occurrences_between(
            NaiveDate::from_ymd_opt(1997, 9, 1).unwrap(),
            NaiveDate::from_ymd_opt(1997, 10, 2).unwrap(),
        );
        assert!(
            occ.iter()
                .any(|o| o.start.date().to_string() == "1997-09-02")
        );
        assert!(
            occ.iter()
                .any(|o| o.start.date().to_string() == "1997-09-04")
        );
        assert!(occ.iter().all(|o| {
            use chrono::Datelike;
            matches!(o.start.weekday().num_days_from_monday(), 1 | 3)
        }));
        assert_eq!(occ.len(), 10);
    }

    #[test]
    fn expands_monthly_ordinal_and_negative_days() {
        let path = temp_path("monthly");
        let mut db = Db::open(&path).unwrap();
        let mut event = Event::all_day(
            NaiveDate::from_ymd_opt(1997, 9, 7).unwrap(),
            1,
            "First and last Sunday",
        );
        event.recurrence = Some(crate::model::Recurrence {
            frequency: crate::model::Frequency::Monthly,
            interval: 2,
            until: Some(NaiveDate::from_ymd_opt(1997, 12, 31).unwrap()),
            by_month: vec![],
            by_month_day: vec![],
            by_week_day: vec![7, -7],
        });
        db.add(event).unwrap();
        let occ = db.occurrences_between(
            NaiveDate::from_ymd_opt(1997, 9, 1).unwrap(),
            NaiveDate::from_ymd_opt(1997, 12, 31).unwrap(),
        );
        let dates: Vec<String> = occ.iter().map(|o| o.start.date().to_string()).collect();
        assert_eq!(
            dates,
            vec!["1997-09-07", "1997-09-28", "1997-11-02", "1997-11-30"]
        );

        let mut monthdays = Event::all_day(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(), 2, "MD");
        monthdays.recurrence = Some(crate::model::Recurrence {
            frequency: crate::model::Frequency::Monthly,
            interval: 1,
            until: Some(NaiveDate::from_ymd_opt(2026, 3, 31).unwrap()),
            by_month: vec![],
            by_month_day: vec![1, -1],
            by_week_day: vec![],
        });
        let dates = crate::recurrence::occurrence_dates(
            &monthdays,
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            NaiveDate::from_ymd_opt(2026, 3, 31).unwrap(),
        );
        let strings: Vec<String> = dates.iter().map(|d| d.to_string()).collect();
        assert_eq!(
            strings,
            vec![
                "2026-01-01",
                "2026-01-31",
                "2026-02-01",
                "2026-02-28",
                "2026-03-01",
                "2026-03-31"
            ]
        );
    }

    #[test]
    fn expands_yearly_ordinals_and_bymonth() {
        let mut event = Event::all_day(
            NaiveDate::from_ymd_opt(1997, 5, 19).unwrap(),
            1,
            "20th Monday",
        );
        event.recurrence = Some(crate::model::Recurrence {
            frequency: crate::model::Frequency::Yearly,
            interval: 1,
            until: Some(NaiveDate::from_ymd_opt(1998, 12, 31).unwrap()),
            by_month: vec![],
            by_month_day: vec![],
            by_week_day: vec![141],
        });
        let dates = crate::recurrence::occurrence_dates(
            &event,
            NaiveDate::from_ymd_opt(1997, 1, 1).unwrap(),
            NaiveDate::from_ymd_opt(1998, 12, 31).unwrap(),
        );
        assert_eq!(
            dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(),
            vec!["1997-05-19", "1998-05-18"]
        );

        let last_sunday_march = Event {
            kind: ItemKind::AllDay { id: 2 },
            start: NaiveDate::from_ymd_opt(1997, 3, 30)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap(),
            duration_secs: 86_400,
            summary: "Last Sunday in March".into(),
            description: None,
            uid: None,
            last_modified: None,
            alarm: false,
            recurrence: Some(crate::model::Recurrence {
                frequency: crate::model::Frequency::Yearly,
                interval: 1,
                until: Some(NaiveDate::from_ymd_opt(1999, 12, 31).unwrap()),
                by_month: vec![3],
                by_month_day: vec![],
                by_week_day: vec![-7],
            }),
            exceptions: vec![],
        };
        let dates = crate::recurrence::occurrence_dates(
            &last_sunday_march,
            NaiveDate::from_ymd_opt(1997, 1, 1).unwrap(),
            NaiveDate::from_ymd_opt(1999, 12, 31).unwrap(),
        );
        assert_eq!(
            dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(),
            vec!["1997-03-30", "1998-03-29", "1999-03-28"]
        );
    }

    #[test]
    fn sorts_all_day_items_before_timed_items() {
        let path = temp_path("sort");
        let mut db = Db::open(&path).unwrap();
        db.add(Event::timed(dt(2026, 1, 5, 8, 0), dt(2026, 1, 5, 9, 0), "Early").unwrap())
            .unwrap();
        db.add(Event::all_day(
            NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
            1,
            "All day",
        ))
        .unwrap();
        db.add(Event::timed(dt(2026, 1, 4, 23, 0), dt(2026, 1, 5, 1, 0), "Overnight").unwrap())
            .unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let summaries: Vec<&str> = db
            .occurrences_on_day(day)
            .iter()
            .map(|o| db.events()[o.event_index].summary.as_str())
            .collect();
        assert_eq!(summaries, vec!["All day", "Overnight", "Early"]);
    }

    #[test]
    fn zero_duration_appointment_is_visible_on_its_day() {
        let path = temp_path("zero");
        let mut db = Db::open(&path).unwrap();
        db.add(Event::timed_with_duration(
            dt(2026, 1, 5, 12, 0),
            0,
            "Instant",
        ))
        .unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        assert_eq!(db.occurrences_on_day(day).len(), 1);
    }
}
