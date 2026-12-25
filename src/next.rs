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
    format!("next appointment:\n   [{hours:02}:{mins:02}] {summary}\n")
}

#[allow(dead_code)]
fn _unused(_: NaiveDate, _: &Event) {}
