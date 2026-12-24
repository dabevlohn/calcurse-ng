use chrono::{Duration, NaiveDate};

use crate::model::Event;

/// Start dates of occurrences that can intersect the inclusive date range.
pub fn occurrence_dates(event: &Event, from: NaiveDate, to: NaiveDate) -> Vec<NaiveDate> {
    if let Some(until) = event.until_date() {
        if until < from {
            return Vec::new();
        }
    }
    let earliest = from - Duration::days(event.span_days());
    if event.recurrence.is_none() {
        let start = event.start_date();
        return if start <= to && start >= earliest {
            vec![start]
        } else {
            Vec::new()
        };
    }

    let mut date = event.start_date().max(earliest);
    let last = match event.until_date() {
        Some(until) => to.min(until),
        None => to,
    };
    let mut dates = Vec::new();
    while date <= last {
        if event.occurs_on(date) {
            dates.push(date);
        }
        let Some(next) = date.succ_opt() else {
            break;
        };
        date = next;
    }
    dates
}
