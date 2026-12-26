use std::collections::{BTreeMap, HashSet};

use chrono::{Datelike, Duration, NaiveDate, Timelike};
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};

use crate::app::{App, Focus, Mode, OccKey};
use crate::db::{Db, Occurrence};

pub const MIN_WIDTH: u16 = 50;
pub const MIN_HEIGHT: u16 = 12;
const LEFT_WIDTH: u16 = 23;
const CALENDAR_HEIGHT: u16 = 10;
const WINDOW_DAYS: i64 = 370;

const WEEKDAYS: [&str; 7] = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"];
const MONTHS: [&str; 12] = [
    "Январь",
    "Февраль",
    "Март",
    "Апрель",
    "Май",
    "Июнь",
    "Июль",
    "Август",
    "Сентябрь",
    "Октябрь",
    "Ноябрь",
    "Декабрь",
];

const WEEK_NUMBER_COLOR: Color = Color::Rgb(96, 96, 96);
const PALE_GREEN: Color = Color::Rgb(160, 210, 160);
const PALE_YELLOW: Color = Color::Rgb(235, 225, 165);

pub fn base_style() -> Style {
    Style::default().fg(Color::Gray)
}

#[derive(Debug, Clone, Copy)]
pub struct UiLayout {
    pub main: Rect,
    pub hint: Rect,
    pub calendar: Rect,
    pub calendar_header: Rect,
    pub right_header: Rect,
    pub list: Rect,
}

pub fn layout(area: Rect) -> UiLayout {
    let hint_height = area.height.min(1);
    let main = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: area.height.saturating_sub(hint_height),
    };
    let hint = Rect {
        x: area.x,
        y: area.y + main.height,
        width: area.width,
        height: hint_height,
    };
    let left_width = LEFT_WIDTH.min(main.width);
    let calendar = Rect {
        x: main.x,
        y: main.y,
        width: left_width,
        height: CALENDAR_HEIGHT.min(main.height),
    };
    let calendar_header = Rect {
        x: calendar.x,
        y: calendar.y,
        width: calendar.width,
        height: calendar.height.min(1),
    };
    let right_x = main.x + left_width;
    let right_width = main.width.saturating_sub(left_width);
    let right_header = Rect {
        x: right_x,
        y: main.y,
        width: right_width,
        height: main.height.min(1),
    };
    let list = Rect {
        x: right_x,
        y: main.y + 1,
        width: right_width,
        height: main.height.saturating_sub(1),
    };
    UiLayout {
        main,
        hint,
        calendar,
        calendar_header,
        right_header,
        list,
    }
}

#[derive(Debug, Clone)]
pub struct CalendarGeometry {
    pub area: Rect,
    pub header: Rect,
    pub grid_width: u16,
    pub weeks: Vec<NaiveDate>,
    pub cells: Vec<(Rect, NaiveDate)>,
}

fn row_y(weekday_monday_zero: usize) -> u16 {
    if weekday_monday_zero < 5 {
        1 + weekday_monday_zero as u16
    } else {
        2 + weekday_monday_zero as u16
    }
}

pub fn calendar_geometry(area: Rect, selected_day: NaiveDate) -> CalendarGeometry {
    let first = selected_day
        .with_day(1)
        .expect("first day of month is valid");
    let last = first + Duration::days(days_in_month(first) as i64 - 1);
    let start = first - Duration::days(first.weekday().num_days_from_monday() as i64);
    let span_days = (last - start).num_days() as u32 + 1;
    let week_count = span_days.div_ceil(7) as usize;
    let grid_width = (3 + week_count as u16 * 3).min(area.width);
    let mut weeks = Vec::with_capacity(week_count);
    for week in 0..week_count {
        weeks.push(start + Duration::days(week as i64 * 7));
    }
    let mut cells = Vec::new();
    for (week_idx, week_start) in weeks.iter().enumerate() {
        for day_offset in 0..7 {
            let date = *week_start + Duration::days(day_offset);
            if date.month() == first.month() && date.year() == first.year() {
                let y = area.y + row_y(day_offset as usize);
                if y < area.y + area.height {
                    let x = area.x + 3 + week_idx as u16 * 3;
                    if x < area.x + area.width {
                        let width = 3.min(area.x + area.width - x);
                        cells.push((Rect::new(x, y, width, 1), date));
                    }
                }
            }
        }
    }
    let header = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: area.height.min(1),
    };
    CalendarGeometry {
        area,
        header,
        grid_width,
        weeks,
        cells,
    }
}

fn days_in_month(date: NaiveDate) -> u32 {
    crate::model::days_in_month(date)
}

/// `ncal -w` prints the `%U` week number of the Sunday ending a
/// Monday-start week.
fn week_number(week_start: NaiveDate) -> u32 {
    let sunday = week_start + Duration::days(6);
    let yday0 = sunday.ordinal0();
    let wday_sunday0 = sunday.weekday().num_days_from_sunday();
    (yday0 + 7 - wday_sunday0) / 7
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Header,
    Item,
    Border,
    Blank,
}

#[derive(Debug, Clone)]
pub struct DisplayRow {
    pub text: String,
    pub day: NaiveDate,
    pub occurrence: Option<OccKey>,
    pub selected: bool,
    pub kind: RowKind,
}

fn chars_fit(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count >= width {
        text.chars().take(width).collect()
    } else {
        let mut out = text.to_string();
        out.extend(std::iter::repeat_n(' ', width - count));
        out
    }
}

fn fit_left(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    text.chars().take(width).collect()
}

fn border_line(width: u16, top: bool) -> String {
    let w = width as usize;
    if w == 0 {
        return String::new();
    }
    if w == 1 {
        return "─".to_string();
    }
    let (left, right) = if top { ('╭', '╮') } else { ('╰', '╯') };
    let mut s = String::with_capacity(w * 3);
    s.push(left);
    for _ in 0..w - 2 {
        s.push('─');
    }
    s.push(right);
    s
}

fn boxed_line(content: &str, width: u16) -> String {
    let w = width as usize;
    if w < 4 {
        return fit_left(content, w);
    }
    format!("│ {} │", chars_fit(&fit_left(content, w - 4), w - 4))
}

fn format_date_ru(date: NaiveDate) -> String {
    format!("{:02}.{:02}.{:04}", date.day(), date.month(), date.year())
}

pub fn format_date_public(date: NaiveDate) -> String {
    format_date_ru(date)
}

/// Replace terminal control characters (except newlines and tabs) so
/// untrusted text cannot emit escape sequences to the terminal.
pub fn sanitize_terminal(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Single-line variant: replace every control character, including newlines.
pub fn sanitize_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn format_date_short(date: NaiveDate) -> String {
    format!("{:02}.{:02}", date.day(), date.month())
}

fn weekday_short(date: NaiveDate) -> &'static str {
    WEEKDAYS[date.weekday().num_days_from_monday() as usize]
}

fn hhmm(dt: chrono::NaiveDateTime) -> String {
    format!("{:02}:{:02}", dt.hour(), dt.minute())
}

fn note_mark(event: &crate::model::Event) -> &'static str {
    if event.description.is_some() {
        "# "
    } else {
        ""
    }
}

fn item_text(event: &crate::model::Event, occurrence: &Occurrence) -> String {
    let summary = format!("{}{}", note_mark(event), event.summary);
    if event.is_all_day() {
        format!("• {summary}")
    } else if occurrence.end <= occurrence.start {
        format!("{} {summary}", hhmm(occurrence.start))
    } else if occurrence.end.date() != occurrence.start.date() {
        format!(
            "{}–{} {} {summary}",
            hhmm(occurrence.start),
            format_date_short(occurrence.end.date()),
            hhmm(occurrence.end),
        )
    } else {
        format!(
            "{}–{} {summary}",
            hhmm(occurrence.start),
            hhmm(occurrence.end),
        )
    }
}

fn make_row(
    text: String,
    day: NaiveDate,
    occurrence: Option<OccKey>,
    selected: bool,
    kind: RowKind,
) -> DisplayRow {
    DisplayRow {
        text,
        day,
        occurrence,
        selected,
        kind,
    }
}

pub fn build_rows(
    db: &Db,
    selected_day: NaiveDate,
    selected_occ: Option<OccKey>,
    width: u16,
) -> Vec<DisplayRow> {
    build_rows_marked(db, selected_day, selected_occ, width, &HashSet::new())
}

pub fn build_rows_marked(
    db: &Db,
    selected_day: NaiveDate,
    selected_occ: Option<OccKey>,
    width: u16,
    marked: &HashSet<OccKey>,
) -> Vec<DisplayRow> {
    let from = selected_day - Duration::days(WINDOW_DAYS);
    let to = selected_day + Duration::days(WINDOW_DAYS);
    let mut by_day: BTreeMap<NaiveDate, Vec<Occurrence>> = BTreeMap::new();

    for occurrence in db.occurrences_between(from, to) {
        let event = &db.events()[occurrence.event_index];
        if event.is_all_day() {
            by_day
                .entry(occurrence.start.date())
                .or_default()
                .push(occurrence);
        } else if occurrence.end <= occurrence.start {
            if (from..=to).contains(&occurrence.start.date()) {
                by_day
                    .entry(occurrence.start.date())
                    .or_default()
                    .push(occurrence);
            }
        } else {
            let last = (occurrence.end - Duration::nanoseconds(1)).date();
            let mut date = occurrence.start.date().max(from);
            let end = last.min(to);
            while date <= end {
                by_day.entry(date).or_default().push(occurrence.clone());
                let Some(next) = date.succ_opt() else {
                    break;
                };
                date = next;
            }
        }
    }
    by_day.entry(selected_day).or_default();

    let mut groups: Vec<(NaiveDate, Vec<Occurrence>)> = by_day.into_iter().collect();
    for (_, entries) in &mut groups {
        entries.sort_by(|a, b| {
            let ea = &db.events()[a.event_index];
            let eb = &db.events()[b.event_index];
            (
                !ea.is_all_day(),
                a.start.time(),
                &ea.summary,
                a.event_index,
                a.occurrence_date,
            )
                .cmp(&(
                    !eb.is_all_day(),
                    b.start.time(),
                    &eb.summary,
                    b.event_index,
                    b.occurrence_date,
                ))
        });
    }

    let mut rows = Vec::new();
    let group_count = groups.len();
    for (group_idx, (day, entries)) in groups.into_iter().enumerate() {
        let is_selected_day = day == selected_day;
        let header = format!("{}, {}", format_date_ru(day), weekday_short(day));
        if is_selected_day {
            rows.push(make_row(
                border_line(width, true),
                day,
                None,
                false,
                RowKind::Border,
            ));
            rows.push(make_row(
                boxed_line(&header, width),
                day,
                None,
                false,
                RowKind::Header,
            ));
            if entries.is_empty() {
                rows.push(make_row(
                    boxed_line("Нет событий", width),
                    day,
                    None,
                    false,
                    RowKind::Item,
                ));
            }
            for occurrence in &entries {
                let key = OccKey {
                    event_index: occurrence.event_index,
                    occurrence_date: occurrence.occurrence_date,
                    display_date: day,
                };
                let is_selected = selected_occ == Some(key);
                let is_marked = marked.contains(&key);
                let event = &db.events()[occurrence.event_index];
                let marker = match (is_selected, is_marked) {
                    (true, true) => "›✓",
                    (true, false) => "› ",
                    (false, true) => " ✓",
                    (false, false) => "  ",
                };
                let content = format!("{} {}", marker, item_text(event, occurrence));
                rows.push(make_row(
                    boxed_line(&content, width),
                    day,
                    Some(key),
                    is_selected,
                    RowKind::Item,
                ));
            }
            rows.push(make_row(
                border_line(width, false),
                day,
                None,
                false,
                RowKind::Border,
            ));
        } else {
            rows.push(make_row(
                fit_left(&format!("▸ {}", header), width as usize),
                day,
                None,
                false,
                RowKind::Header,
            ));
            for occurrence in &entries {
                let key = OccKey {
                    event_index: occurrence.event_index,
                    occurrence_date: occurrence.occurrence_date,
                    display_date: day,
                };
                let is_selected = selected_occ == Some(key);
                let is_marked = marked.contains(&key);
                let event = &db.events()[occurrence.event_index];
                let marker = match (is_selected, is_marked) {
                    (true, true) => "›✓",
                    (true, false) => "› ",
                    (false, true) => " ✓",
                    (false, false) => "  ",
                };
                rows.push(make_row(
                    fit_left(
                        &format!(" {} {}", marker, item_text(event, occurrence)),
                        width as usize,
                    ),
                    day,
                    Some(key),
                    is_selected,
                    RowKind::Item,
                ));
            }
        }
        if group_idx + 1 < group_count {
            rows.push(make_row(String::new(), day, None, false, RowKind::Blank));
        }
    }
    rows
}

fn calendar_event_dates(db: &Db, first: NaiveDate, last: NaiveDate) -> HashSet<NaiveDate> {
    let mut dates = HashSet::new();
    for occurrence in db.occurrences_between(first, last) {
        let event = &db.events()[occurrence.event_index];
        let start = occurrence.start.date();
        if event.is_all_day() || occurrence.end <= occurrence.start {
            if (first..=last).contains(&start) {
                dates.insert(start);
            }
            continue;
        }
        let last_day = (occurrence.end - Duration::nanoseconds(1)).date();
        let mut day = start.max(first);
        let end = last_day.min(last);
        while day <= end {
            dates.insert(day);
            let Some(next) = day.succ_opt() else {
                break;
            };
            day = next;
        }
    }
    dates
}

fn render_calendar(frame: &mut Frame, app: &App, layout: UiLayout) {
    let area = layout.calendar;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let geom = calendar_geometry(area, app.selected_day);
    let base = base_style();
    let first = app
        .selected_day
        .with_day(1)
        .expect("first day of month is valid");
    let last = first + Duration::days(days_in_month(first) as i64 - 1);
    let event_dates = calendar_event_dates(&app.db, first, last);

    let title = format!(
        "{} {}",
        MONTHS[app.selected_day.month0() as usize],
        app.selected_day.year()
    );
    let mut title_style = base.add_modifier(Modifier::BOLD);
    if app.focus == Focus::Calendar {
        title_style = title_style.add_modifier(Modifier::UNDERLINED);
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(title, title_style))).alignment(Alignment::Center),
        Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        },
    );

    for (weekday, weekday_name) in WEEKDAYS.iter().enumerate() {
        let y = area.y + row_y(weekday);
        if y >= area.y + area.height {
            continue;
        }
        let mut spans = vec![Span::styled(
            format!("{weekday_name:<3}"),
            base.add_modifier(Modifier::BOLD),
        )];
        for (week_idx, week_start) in geom.weeks.iter().enumerate() {
            let date = *week_start + Duration::days(weekday as i64);
            let x = area.x + 3 + week_idx as u16 * 3;
            if x >= area.x + area.width {
                break;
            }
            if date.month() == app.selected_day.month() && date.year() == app.selected_day.year() {
                let mut style = base;
                if event_dates.contains(&date) {
                    style = style.fg(PALE_YELLOW);
                }
                if date == app.selected_day {
                    style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
                }
                spans.push(Span::styled(format!("{:>3}", date.day()), style));
            } else {
                spans.push(Span::styled("   ", base));
            }
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect {
                x: area.x,
                y,
                width: area.width,
                height: 1,
            },
        );
    }

    let separator_y = area.y + 6;
    if separator_y < area.y + area.height {
        let width = geom.grid_width;
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("─".repeat(width as usize), base))),
            Rect {
                x: area.x,
                y: separator_y,
                width,
                height: 1,
            },
        );
    }

    let week_y = area.y + 9;
    if week_y < area.y + area.height {
        let week_style = base.fg(WEEK_NUMBER_COLOR);
        let mut spans = vec![Span::styled("   ", week_style)];
        for week_start in &geom.weeks {
            let number = week_number(*week_start);
            spans.push(Span::styled(format!("{:>3}", number), week_style));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect {
                x: area.x,
                y: week_y,
                width: area.width,
                height: 1,
            },
        );
    }
}

fn render_events(frame: &mut Frame, app: &App, layout: UiLayout) {
    let base = base_style();
    if layout.right_header.width > 0 && layout.right_header.height > 0 {
        let mut style = base.add_modifier(Modifier::BOLD);
        if app.focus == Focus::Events {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(" События", style))),
            layout.right_header,
        );
    }
    if layout.list.width == 0 || layout.list.height == 0 {
        return;
    }
    let rows = build_rows_marked(
        &app.db,
        app.selected_day,
        app.selected_occ,
        layout.list.width,
        &app.marked,
    );
    let lines: Vec<Line> = rows
        .iter()
        .map(|row| {
            let mut style = base;
            style = match row.kind {
                RowKind::Header => style.add_modifier(Modifier::BOLD),
                RowKind::Item if row.selected => style.add_modifier(Modifier::BOLD),
                _ => style,
            };
            Line::from(Span::styled(row.text.clone(), style))
        })
        .collect();
    let scroll = app.scroll.min(u16::MAX as usize) as u16;
    frame.render_widget(
        Paragraph::new(Text::from(lines)).scroll((scroll, 0)),
        layout.list,
    );
}

fn tail_fit(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= width {
        text.to_string()
    } else {
        text.chars().skip(count - width).collect()
    }
}

fn render_bottom(frame: &mut Frame, app: &App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = area.width as usize;
    let base = base_style();
    let line = match &app.mode {
        Mode::Normal => {
            if let Some(message) = &app.message {
                tail_fit(message, width)
            } else if app.focus == Focus::Calendar {
                tail_fit(
                    "q Выход Tab События a Добавить ^G Сегодня hjkl Ход s Синх.",
                    width,
                )
            } else {
                tail_fit(
                    "q Выход Tab Кал. a Доб. e Изм. d Удал. n Зам. v Вид Space Метка i Имп. x Эксп. s Синх. ↑↓",
                    width,
                )
            }
        }
        Mode::Prompt(prompt) => {
            let before = &prompt.input[..prompt.cursor];
            let after = &prompt.input[prompt.cursor..];
            let error = prompt
                .error
                .as_ref()
                .map(|e| format!("{}  ", e))
                .unwrap_or_default();
            let full = format!("{}{} {}▏{}", error, prompt.message, before, after);
            tail_fit(&full, width)
        }
        Mode::Choice(choice) => {
            let keys: Vec<String> = choice
                .options
                .iter()
                .map(|(key, _)| key.to_string())
                .collect();
            let full = format!("{} [{}]", choice.message, keys.join("/"));
            tail_fit(&full, width)
        }
        Mode::View(_) => tail_fit("Esc/q Закрыть", width),
    };
    frame.render_widget(Paragraph::new(Line::from(Span::styled(line, base))), area);
}

fn render_view(frame: &mut Frame, view: &crate::app::ViewState, area: Rect) {
    let base = base_style();
    let width = (area.width.saturating_mul(3) / 4)
        .max(40)
        .min(area.width.saturating_sub(2));
    let height = (area.height.saturating_mul(3) / 5)
        .max(8)
        .min(area.height.saturating_sub(2));
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let title = fit_left(&view.title, popup.width.saturating_sub(4) as usize);
    let block = Block::bordered()
        .border_type(BorderType::Plain)
        .border_style(base.fg(PALE_GREEN))
        .style(base)
        .title(Span::styled(title, base.add_modifier(Modifier::BOLD)));
    frame.render_widget(
        Paragraph::new(view.note.clone())
            .style(base)
            .wrap(Wrap { trim: false })
            .block(block),
        popup,
    );
}

pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let base = base_style();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        let msg = format!(
            "Терминал слишком мал: нужно минимум {}x{}. Esc/q — выход.",
            MIN_WIDTH, MIN_HEIGHT
        );
        let line = fit_left(&msg, area.width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(line, base))),
            Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: 1,
            },
        );
        return;
    }
    let layout = layout(area);
    render_calendar(frame, app, layout);
    render_events(frame, app, layout);
    render_bottom(frame, app, layout.hint);
    if let Mode::View(view) = &app.mode {
        render_view(frame, view, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::db::Db;
    use chrono::NaiveDate;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn test_app(name: &str) -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rcal-render-test-{}-{}-{}",
            name,
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("apts");
        let app = App::new_on(Db::open(&path).unwrap(), date(2026, 12, 24));
        (app, path)
    }

    fn render_to_buffer(app: &App, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn buffer_text(buffer: &Buffer) -> String {
        let width = buffer.area.width as usize;
        buffer
            .content
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_russian_calendar_and_empty_selected_day_box() {
        let (mut app, path) = test_app("empty");
        app.set_screen(80, 24);
        let buffer = render_to_buffer(&app, 80, 24);
        let text = buffer_text(&buffer);
        assert!(text.contains("Декабрь 2026"));
        for label in WEEKDAYS {
            assert!(text.contains(label), "missing {label}");
        }
        assert!(text.contains('╭'));
        assert!(text.contains('╰'));
        assert!(text.contains("Нет событий"));
        assert!(text.contains("24.12.2026, Чт"));
        assert!(text.contains('─'));
        assert!(text.contains("49") || text.contains("53"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn border_moves_to_newly_selected_day() {
        let (mut app, path) = test_app("box");
        app.db.add_all_day(date(2026, 12, 24), "Первый").unwrap();
        app.db.add_all_day(date(2026, 12, 25), "Второй").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        app.focus = Focus::Events;
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        ));
        let rows = build_rows(&app.db, app.selected_day, app.selected_occ, 40);
        let selected_rows: Vec<&DisplayRow> = rows
            .iter()
            .filter(|r| r.day == date(2026, 12, 25) && r.kind != RowKind::Blank)
            .collect();
        assert_eq!(selected_rows.first().unwrap().kind, RowKind::Border);
        assert_eq!(selected_rows.last().unwrap().kind, RowKind::Border);
        assert!(
            selected_rows
                .iter()
                .any(|r| r.text.contains("Второй") && r.selected)
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.day == date(2026, 12, 24) && r.kind == RowKind::Border)
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn calendar_geometry_maps_all_month_days_for_clicking() {
        let area = Rect::new(0, 0, 80, 24);
        let lay = layout(area);
        let geom = calendar_geometry(lay.calendar, date(2026, 12, 24));
        assert_eq!(geom.weeks.len(), 5);
        assert_eq!(geom.cells.len(), 31);
        let cell31 = geom
            .cells
            .iter()
            .find(|(_, d)| *d == date(2026, 12, 31))
            .unwrap();
        assert_eq!(cell31.0.y, lay.calendar.y + row_y(3));
        let feb = calendar_geometry(lay.calendar, date(2021, 2, 10));
        assert_eq!(feb.weeks.len(), 4);
        assert_eq!(feb.cells.len(), 28);
    }

    #[test]
    fn week_numbers_match_ncal() {
        // ncal -M -w 12 2026: 49 50 51 52 1
        assert_eq!(week_number(date(2026, 11, 30)), 49);
        assert_eq!(week_number(date(2026, 12, 7)), 50);
        assert_eq!(week_number(date(2026, 12, 14)), 51);
        assert_eq!(week_number(date(2026, 12, 21)), 52);
        assert_eq!(week_number(date(2026, 12, 28)), 1);
        // ncal -M -w 1 2025: 1 2 3 4 5
        assert_eq!(week_number(date(2024, 12, 30)), 1);
        // ncal -M -w 2 2025: 5 6 7 8 9
        assert_eq!(week_number(date(2025, 1, 27)), 5);
        // ncal -M -w 12 2025: 49 50 51 52 1
        assert_eq!(week_number(date(2025, 12, 22)), 52);
        assert_eq!(week_number(date(2025, 12, 29)), 1);
    }

    #[test]
    fn calendar_uses_pale_yellow_for_days_with_events_and_dimmer_week_numbers() {
        let (mut app, path) = test_app("colors");
        app.db.add_all_day(date(2026, 12, 24), "Событие").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        let buffer = render_to_buffer(&app, 80, 24);
        let lay = layout(Rect::new(0, 0, 80, 24));
        for cell in &buffer.content {
            assert_eq!(
                cell.bg,
                Color::Reset,
                "background must stay terminal default"
            );
        }
        let geom = calendar_geometry(lay.calendar, app.selected_day);
        let event_cell = geom
            .cells
            .iter()
            .find(|(_, d)| *d == date(2026, 12, 24))
            .map(|(r, _)| *r)
            .unwrap();
        assert_eq!(buffer[(event_cell.x, event_cell.y)].fg, PALE_YELLOW);
        let plain_cell = geom
            .cells
            .iter()
            .find(|(_, d)| *d == date(2026, 12, 25))
            .map(|(r, _)| *r)
            .unwrap();
        assert_eq!(buffer[(plain_cell.x, plain_cell.y)].fg, Color::Gray);

        let week_y = lay.calendar.y + 9;
        let week_cells: Vec<_> = (0..80)
            .filter_map(|x| {
                let cell = &buffer[(x, week_y)];
                (cell.symbol() != " ").then_some(cell)
            })
            .collect();
        assert!(!week_cells.is_empty());
        assert!(week_cells.iter().all(|cell| cell.fg == WEEK_NUMBER_COLOR));
        assert_ne!(
            buffer[(0, lay.calendar.y + 1)].fg,
            WEEK_NUMBER_COLOR,
            "weekday labels must stay brighter than week numbers"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn terminal_sanitizers_strip_control_characters() {
        assert_eq!(
            sanitize_terminal("ok\x1b[31m\n\ttext\x07"),
            "ok [31m\n\ttext "
        );
        assert_eq!(sanitize_line("ok\r\n\x1b"), "ok   ");
    }

    #[test]
    fn too_small_terminal_has_message_instead_of_overlap() {
        let (mut app, path) = test_app("small");
        app.set_screen(30, 8);
        let buffer = render_to_buffer(&app, 30, 8);
        let text = buffer_text(&buffer);
        assert!(text.contains("Терминал слишком мал"));
        assert!(!text.contains("Декабрь"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn noted_event_has_hash_and_enter_renders_thin_popup_with_note() {
        let (mut app, path) = test_app("popup");
        let mut event = crate::model::Event::all_day(date(2026, 12, 24), 1, "Заголовок");
        event.description = Some("1".into());
        app.db.add(event).unwrap();
        let notes = path.parent().unwrap().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("1"), "Текст заметки\nВторая строка").unwrap();
        app.set_screen(80, 24);
        app.set_selected_day(date(2026, 12, 24));
        app.focus = Focus::Events;

        let before = buffer_text(&render_to_buffer(&app, 80, 24));
        assert!(before.contains("# Заголовок"), "{before}");

        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        let buffer = render_to_buffer(&app, 80, 24);
        let text = buffer_text(&buffer);
        assert!(text.contains('┌'), "{text}");
        assert!(text.contains('┐'), "{text}");
        assert!(text.contains('└'), "{text}");
        assert!(text.contains('┘'), "{text}");
        assert!(text.contains("Заголовок"), "{text}");
        assert!(text.contains("Текст заметки"), "{text}");
        assert!(text.contains("Вторая строка"), "{text}");
        let corner = buffer
            .content
            .iter()
            .find(|cell| cell.symbol() == "┌")
            .expect("popup corner");
        assert_eq!(corner.fg, PALE_GREEN);
        let body = buffer
            .content
            .iter()
            .find(|cell| cell.symbol() == "Т")
            .expect("popup text");
        assert_ne!(body.fg, PALE_GREEN, "only the popup frame should be green");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
