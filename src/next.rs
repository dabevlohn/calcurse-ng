use chrono::{Duration, NaiveDate, NaiveDateTime};

use crate::db::Db;
use crate::model::Event;

/// Returns the next timed appointment strictly after `now` and within the
/// upcoming 24 hours, matching `calcurse -n`.
pub fn next_appointment(db: &Db, now: NaiveDateTime) -> Option<(NaiveDateTime, String)> {
    let deadline = now + Duration::days(1);
    let mut best: Option<(NaiveDateTime, String)> = None;

    for event in db.events() {
        if event.is_all_day() {
            continue;
        }
        if event.recurrence.is_none() {
            if event.start > now && event.start <= deadline {
                consider(&mut best, event.start, &event.summary);
            }
        } else {
            for date in [now.date(), now.date() + Duration::days(1)] {
                if !event.occurs_on(date) {
                    continue;
                }
                let start = event.occurrence_start(date);
                if start > now && start < deadline {
                    consider(&mut best, start, &event.summary);
                }
            }
        }
    }
    best
}

fn consider(best: &mut Option<(NaiveDateTime, String)>, time: NaiveDateTime, summary: &str) {
    match best {
        Some((current, _)) if *current <= time => {}
        _ => *best = Some((time, summary.to_string())),
    }
}

pub fn format_next(now: NaiveDateTime, found: Option<(NaiveDateTime, String)>) -> String {
    let Some((when, summary)) = found else {
        return String::new();
    };
    let seconds = (when - now).num_seconds().max(0);
    let minutes = (seconds + 59) / 60;
    let hours = minutes / 60;
    let mins = minutes % 60;
    let summary = crate::ui::sanitize_line(&summary);
    format!("next appointment:\n   [{hours:02}:{mins:02}] {summary}\n")
}

#[allow(dead_code)]
fn _unused(_: NaiveDate, _: &Event) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::model::{Event, Frequency, ItemKind, Recurrence};
    use chrono::NaiveDate;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_db(name: &str) -> (Db, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rcal-next-test-{}-{}-{}",
            name,
            std::process::id(),
            TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("apts");
        (Db::open(&path).unwrap(), path)
    }

    fn dt(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, s)
            .unwrap()
    }

    fn appt(start: NaiveDateTime, summary: &str) -> Event {
        Event::timed(start, start + Duration::minutes(30), summary).unwrap()
    }

    #[test]
    fn matches_calcurse_next_golden_rounding() {
        let (mut db, path) = temp_db("golden");
        db.add(appt(
            dt(1912, 7, 10, 17, 47, 0),
            "Impersonating integer broils blame",
        ))
        .unwrap();
        let found = next_appointment(&db, dt(1912, 7, 10, 4, 10, 0));
        assert_eq!(
            format_next(dt(1912, 7, 10, 4, 10, 0), found),
            "next appointment:\n   [13:37] Impersonating integer broils blame\n"
        );
        let found = next_appointment(&db, dt(1912, 7, 10, 4, 9, 59));
        assert_eq!(
            format_next(dt(1912, 7, 10, 4, 9, 59), found),
            "next appointment:\n   [13:38] Impersonating integer broils blame\n"
        );
        let found = next_appointment(&db, dt(1912, 7, 10, 4, 10, 1));
        assert_eq!(
            format_next(dt(1912, 7, 10, 4, 10, 1), found),
            "next appointment:\n   [13:37] Impersonating integer broils blame\n"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ignores_all_day_past_and_beyond_24_hours() {
        let (mut db, path) = temp_db("filters");
        db.add(Event::all_day(
            NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(),
            1,
            "All day",
        ))
        .unwrap();
        db.add(appt(dt(2026, 12, 24, 8, 0, 0), "Past")).unwrap();
        db.add(appt(dt(2026, 12, 25, 10, 0, 1), "Too far")).unwrap();
        let now = dt(2026, 12, 24, 10, 0, 0);
        assert!(next_appointment(&db, now).is_none());
        assert_eq!(format_next(now, None), "");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn includes_recurring_occurrences_with_exceptions_and_tomorrow() {
        let (mut db, path) = temp_db("recurring");
        let base = dt(2026, 12, 20, 9, 0, 0);
        let mut event = Event::timed(base, base + Duration::hours(1), "Daily").unwrap();
        event.recurrence = Some(Recurrence {
            frequency: Frequency::Daily,
            interval: 1,
            until: Some(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()),
            by_month: vec![],
            by_month_day: vec![],
            by_week_day: vec![],
        });
        db.add(event).unwrap();
        let now = dt(2026, 12, 24, 8, 0, 0);
        let found = next_appointment(&db, now).unwrap();
        assert_eq!(found.0, dt(2026, 12, 24, 9, 0, 0));
        let found = next_appointment(&db, dt(2026, 12, 24, 10, 0, 0)).unwrap();
        assert_eq!(found.0, dt(2026, 12, 25, 9, 0, 0));

        let mut edited = db.events()[0].clone();
        edited.exceptions = vec![NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()];
        db.update(0, edited).unwrap();
        let found = next_appointment(&db, dt(2026, 12, 24, 10, 0, 0)).unwrap();
        assert_eq!(found.0, dt(2026, 12, 25, 9, 0, 0));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn chooses_earliest_timed_event() {
        let (mut db, path) = temp_db("earliest");
        let now = dt(2026, 12, 24, 10, 0, 0);
        db.add(appt(dt(2026, 12, 24, 15, 0, 0), "Later")).unwrap();
        db.add(appt(dt(2026, 12, 24, 11, 0, 0), "Sooner")).unwrap();
        let (when, summary) = next_appointment(&db, now).unwrap();
        assert_eq!(when, dt(2026, 12, 24, 11, 0, 0));
        assert_eq!(summary, "Sooner");
        let _ = ItemKind::Timed;
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn format_next_sanitizes_terminal_control_characters() {
        let now = dt(2026, 12, 24, 10, 0, 0);
        let when = dt(2026, 12, 24, 11, 0, 0);
        let out = format_next(now, Some((when, "bad\x1b[31m\nnext".into())));
        assert!(!out.contains('\x1b'));
        assert_eq!(out.lines().count(), 2);
    }
}
