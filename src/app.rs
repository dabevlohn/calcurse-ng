use std::collections::HashSet;
use std::path::PathBuf;

use chrono::{Local, NaiveDate, NaiveDateTime};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::db::Db;
use crate::input::{days_shift, parse_end, parse_start, parse_start_edit, shift_month, shift_year};
use crate::model::{Event, duration_between};
use crate::notes::{self, PendingNote};
use crate::ui::{self, RowKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Calendar,
    Events,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OccKey {
    pub event_index: usize,
    pub occurrence_date: NaiveDate,
    pub display_date: NaiveDate,
}

#[derive(Debug, Clone)]
pub enum PromptKind {
    AddStart,
    AddEnd {
        start: NaiveDateTime,
    },
    AddSummary {
        start: NaiveDateTime,
        end: NaiveDateTime,
        all_day: bool,
    },
    EditSummary {
        index: usize,
    },
    EditStart {
        index: usize,
    },
    EditEnd {
        index: usize,
    },
    Move {
        index: usize,
    },
    ImportPath,
    ExportPath {
        scope: ExportUiScope,
    },
}

#[derive(Debug, Clone)]
pub enum ExportUiScope {
    One(OccKey),
    Marked(Vec<OccKey>),
    All,
}

#[derive(Debug, Clone)]
pub struct PromptState {
    pub message: String,
    pub input: String,
    pub cursor: usize,
    pub error: Option<String>,
    pub kind: PromptKind,
}

#[derive(Debug, Clone)]
pub enum ChoiceAction {
    EditStart(usize),
    EditEnd(usize),
    EditSummary(usize),
    EditMove(usize),
    DeleteOccurrence {
        index: usize,
        occurrence_date: NaiveDate,
    },
    DeleteAll(usize),
    ExportOne,
    ExportMarked,
    ExportAll,
}

#[derive(Debug, Clone)]
pub struct ChoiceState {
    pub message: String,
    pub options: Vec<(char, ChoiceAction)>,
}

#[derive(Debug, Clone)]
pub struct ViewState {
    pub title: String,
    pub note: String,
}

#[derive(Debug, Clone)]
pub enum Mode {
    Normal,
    Prompt(PromptState),
    Choice(ChoiceState),
    View(ViewState),
}

impl Mode {
    pub fn is_normal(&self) -> bool {
        matches!(self, Mode::Normal)
    }
    pub fn is_prompt(&self) -> bool {
        matches!(self, Mode::Prompt(_))
    }
    pub fn is_choice(&self) -> bool {
        matches!(self, Mode::Choice(_))
    }
}

pub struct App {
    pub db: Db,
    pub today: NaiveDate,
    pub selected_day: NaiveDate,
    pub focus: Focus,
    pub selected_occ: Option<OccKey>,
    pub scroll: usize,
    pub mode: Mode,
    pub screen: Rect,
    pub message: Option<String>,
    pub marked: HashSet<OccKey>,
    pub quit: bool,
    pub note_text: String,
    pub note_scroll: usize,
    pub note_selection: Option<ui::NoteSelection>,
    note_event: Option<OccKey>,
    note_token: Option<String>,
    note_dragging: bool,
    pending_note: Option<PendingNote>,
    pending_clipboard: Option<String>,
    sync_requested: bool,
}

impl App {
    pub fn new(db: Db) -> Self {
        Self::new_on(db, Local::now().date_naive())
    }

    pub fn new_on(db: Db, today: NaiveDate) -> Self {
        let mut app = Self {
            db,
            today,
            selected_day: today,
            focus: Focus::Calendar,
            selected_occ: None,
            scroll: 0,
            mode: Mode::Normal,
            screen: Rect::new(0, 0, 80, 24),
            message: None,
            marked: HashSet::new(),
            quit: false,
            note_text: String::new(),
            note_scroll: 0,
            note_selection: None,
            note_event: None,
            note_token: None,
            note_dragging: false,
            pending_note: None,
            pending_clipboard: None,
            sync_requested: false,
        };
        app.sync_selection(false);
        app.ensure_visible();
        app
    }

    pub fn set_screen(&mut self, width: u16, height: u16) {
        self.screen = Rect::new(0, 0, width, height);
        self.ensure_visible();
        if ui::layout(self.screen).note.width == 0 {
            self.note_scroll = 0;
            self.note_selection = None;
            self.note_dragging = false;
        }
    }

    fn list_rows(&self) -> (Vec<ui::DisplayRow>, usize) {
        let lay = ui::layout(self.screen);
        let rows = ui::build_rows_marked(
            &self.db,
            self.selected_day,
            self.selected_occ,
            lay.list.width,
            &self.marked,
        );
        (rows, lay.list.height as usize)
    }

    fn sync_note_cache(&mut self) {
        let event = self.selected_occ;
        let token = event
            .and_then(|key| self.db.event(key.event_index))
            .and_then(|event| event.description.as_deref())
            .filter(|token| notes::safe_token(token))
            .map(str::to_string);
        if self.note_event == event && self.note_token == token {
            return;
        }
        self.note_event = event;
        self.note_token = token;
        self.note_text = event
            .and_then(|key| self.db.event(key.event_index))
            .map(|event| load_event_note(&self.db, event))
            .unwrap_or_default();
        self.note_scroll = 0;
        self.note_selection = None;
        self.note_dragging = false;
    }

    fn sync_selection(&mut self, keep_existing: bool) {
        let (rows, _) = self.list_rows();
        let entries: Vec<OccKey> = rows
            .iter()
            .filter(|r| r.day == self.selected_day && r.kind == RowKind::Item)
            .filter_map(|r| r.occurrence)
            .collect();
        let keep = keep_existing
            && self
                .selected_occ
                .is_some_and(|current| entries.contains(&current));
        if !keep {
            self.selected_occ = entries.first().copied();
        }
        self.sync_note_cache();
    }

    fn ensure_visible(&mut self) {
        let (rows, height) = self.list_rows();
        if height == 0 {
            self.scroll = 0;
            return;
        }
        let group_rows: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.day == self.selected_day && r.kind != RowKind::Blank)
            .map(|(idx, _)| idx)
            .collect();
        if group_rows.is_empty() {
            self.scroll = 0;
            return;
        }
        let group_start = *group_rows.first().unwrap();
        let group_end = *group_rows.last().unwrap();
        let group_len = group_end - group_start + 1;
        if group_len <= height {
            if group_start < self.scroll {
                self.scroll = group_start;
            } else if group_end >= self.scroll + height {
                self.scroll = group_end + 1 - height;
            }
        } else if let Some(selected) = self.selected_occ {
            if let Some(row_idx) = rows.iter().position(|r| r.occurrence == Some(selected)) {
                if row_idx < self.scroll {
                    self.scroll = row_idx;
                } else if row_idx >= self.scroll + height {
                    self.scroll = row_idx + 1 - height;
                }
            } else if group_start < self.scroll {
                self.scroll = group_start;
            }
        } else if group_start < self.scroll {
            self.scroll = group_start;
        }
        let max_scroll = rows.len().saturating_sub(height);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub fn set_selected_day(&mut self, date: NaiveDate) {
        self.selected_day = date;
        self.selected_occ = None;
        self.sync_selection(false);
        self.ensure_visible();
    }

    fn refresh_after_mutation(&mut self, preferred: Option<OccKey>) {
        if preferred.is_some() {
            self.selected_occ = preferred;
        }
        self.note_event = None;
        self.note_token = None;
        self.sync_selection(true);
        self.ensure_visible();
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if self.mode.is_normal() {
            self.message = None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
            && self.note_selection.is_some()
        {
            self.copy_note_selection();
            return;
        }
        match &self.mode {
            Mode::Normal => self.handle_normal_key(key),
            Mode::Prompt(_) => self.handle_prompt_key(key),
            Mode::Choice(_) => self.handle_choice_key(key),
            Mode::View(_) => self.handle_view_key(key),
        }
        self.sync_note_cache();
    }

    fn handle_normal_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') if !ctrl => {
                self.quit = true;
                return;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Calendar => Focus::Events,
                    Focus::Events => Focus::Calendar,
                };
                return;
            }
            KeyCode::Char('a') | KeyCode::Char('A') if !ctrl => {
                self.begin_add();
                return;
            }
            KeyCode::Char('e') | KeyCode::Char('E') if !ctrl => {
                if self.focus == Focus::Events {
                    self.begin_edit();
                }
                return;
            }
            KeyCode::Char('d') | KeyCode::Char('D') if !ctrl => {
                if self.focus == Focus::Events {
                    self.begin_delete();
                }
                return;
            }
            KeyCode::Char('v') | KeyCode::Char('V') | KeyCode::Enter if !ctrl => {
                if self.focus == Focus::Events {
                    self.view_selected();
                }
                return;
            }
            KeyCode::Char('n') | KeyCode::Char('N') if !ctrl => {
                if self.focus == Focus::Events {
                    self.begin_note_edit();
                }
                return;
            }
            KeyCode::Char(' ') if !ctrl => {
                if self.focus == Focus::Events
                    && let Some(key) = self.selected_occ
                    && !self.marked.remove(&key)
                {
                    self.marked.insert(key);
                }
                return;
            }
            KeyCode::Char('i') | KeyCode::Char('I') if !ctrl => {
                self.start_prompt(
                    PromptKind::ImportPath,
                    "Импорт из ICS (путь к файлу):",
                    String::new(),
                );
                return;
            }
            KeyCode::Char('x') | KeyCode::Char('X') if !ctrl => {
                self.begin_export();
                return;
            }
            KeyCode::Char('s') | KeyCode::Char('S') if !ctrl => {
                self.sync_requested = true;
                return;
            }
            _ => {}
        }

        if let Some(new_date) = self.date_nav_target(key) {
            self.set_selected_day(new_date);
            return;
        }
        if self.focus == Focus::Events {
            self.handle_events_key(key);
        }
    }

    fn date_nav_target(&self, key: KeyEvent) -> Option<NaiveDate> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let date = self.selected_day;
        let on_calendar = self.focus == Focus::Calendar;
        match key.code {
            KeyCode::Char('g') | KeyCode::Char('G') if ctrl => Some(self.today),
            KeyCode::Char('t') if !ctrl => Some(days_shift(date, 1)),
            KeyCode::Char('T') if !ctrl => Some(days_shift(date, -1)),
            KeyCode::Char('h') | KeyCode::Char('H') if ctrl => Some(days_shift(date, -1)),
            KeyCode::Char('l') | KeyCode::Char('L') if ctrl => Some(days_shift(date, 1)),
            KeyCode::Char('w') if !ctrl => Some(days_shift(date, 7)),
            KeyCode::Char('W') if !ctrl => Some(days_shift(date, -7)),
            KeyCode::Char('k') | KeyCode::Char('K') if ctrl => Some(days_shift(date, -7)),
            KeyCode::Char('m') if !ctrl => Some(shift_month(date, 1)),
            KeyCode::Char('M') if !ctrl => Some(shift_month(date, -1)),
            KeyCode::Char('y') if !ctrl => Some(shift_year(date, 1)),
            KeyCode::Char('Y') if !ctrl => Some(shift_year(date, -1)),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('H') if !ctrl && on_calendar => {
                Some(days_shift(date, -7))
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('L') if !ctrl && on_calendar => {
                Some(days_shift(date, 7))
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('K') if !ctrl && on_calendar => {
                Some(days_shift(date, -1))
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('J') if !ctrl && on_calendar => {
                Some(days_shift(date, 1))
            }
            KeyCode::Char('0') if !ctrl && on_calendar => {
                use chrono::Datelike;
                Some(date - chrono::Duration::days(date.weekday().num_days_from_monday() as i64))
            }
            KeyCode::Char('$') if !ctrl && on_calendar => {
                use chrono::Datelike;
                Some(
                    date + chrono::Duration::days(
                        (6 - date.weekday().num_days_from_monday()) as i64,
                    ),
                )
            }
            _ => None,
        }
    }

    fn handle_events_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('K') if !ctrl => {
                self.move_occurrence_selection(false)
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('J') if !ctrl => {
                self.move_occurrence_selection(true)
            }
            _ => {}
        }
    }

    fn move_occurrence_selection(&mut self, forward: bool) {
        let (rows, _) = self.list_rows();
        let entries: Vec<OccKey> = rows
            .iter()
            .filter(|r| r.kind == RowKind::Item)
            .filter_map(|r| r.occurrence)
            .collect();
        let target = if let Some(current) = self.selected_occ {
            if let Some(pos) = entries.iter().position(|key| *key == current) {
                if forward {
                    entries.get(pos + 1).copied()
                } else {
                    pos.checked_sub(1).and_then(|p| entries.get(p).copied())
                }
            } else {
                None
            }
        } else if forward {
            entries
                .iter()
                .find(|key| key.display_date > self.selected_day)
                .copied()
        } else {
            entries
                .iter()
                .rev()
                .find(|key| key.display_date < self.selected_day)
                .copied()
        };
        if let Some(key) = target {
            self.selected_day = key.display_date;
            self.selected_occ = Some(key);
            self.ensure_visible();
        }
    }

    fn begin_export(&mut self) {
        if self.db.events().is_empty() {
            self.message = Some("Нет событий для экспорта".into());
            return;
        }
        self.mode = Mode::Choice(ChoiceState {
            message: "Экспорт в ICS: (1) одно, (m) отмеченные, (a) все?".into(),
            options: vec![
                ('1', ChoiceAction::ExportOne),
                ('m', ChoiceAction::ExportMarked),
                ('a', ChoiceAction::ExportAll),
            ],
        });
    }

    pub fn take_sync_request(&mut self) -> bool {
        std::mem::take(&mut self.sync_requested)
    }

    pub fn finish_sync(&mut self, result: Result<crate::caldav::SyncReport, String>) {
        match result {
            Ok(report) => {
                self.refresh_after_mutation(None);
                self.message = Some(format!("Синхронизация: {}", report.line()));
            }
            Err(err) => {
                self.refresh_after_mutation(None);
                self.message = Some(format!("Синхронизация не удалась: {err}"));
            }
        }
    }

    fn begin_add(&mut self) {
        self.mode = Mode::Prompt(PromptState {
            message: "Enter start time ([hh:mm] or [hhmm]), leave blank for an all-day event:"
                .into(),
            input: String::new(),
            cursor: 0,
            error: None,
            kind: PromptKind::AddStart,
        });
    }

    fn begin_edit(&mut self) {
        let Some(key) = self.selected_occ else {
            return;
        };
        let Some(event) = self.db.event(key.event_index).cloned() else {
            return;
        };
        if event.is_all_day() {
            self.start_prompt(
                PromptKind::EditSummary {
                    index: key.event_index,
                },
                "Enter the new item description:",
                event.summary,
            );
        } else {
            let idx = key.event_index;
            self.mode = Mode::Choice(ChoiceState {
                message: "Edit: (1) Start time, (2) End time, (3) Description, (4) Move?".into(),
                options: vec![
                    ('1', ChoiceAction::EditStart(idx)),
                    ('2', ChoiceAction::EditEnd(idx)),
                    ('3', ChoiceAction::EditSummary(idx)),
                    ('4', ChoiceAction::EditMove(idx)),
                ],
            });
        }
    }

    fn begin_delete(&mut self) {
        let Some(key) = self.selected_occ else {
            return;
        };
        let Some(event) = self.db.event(key.event_index) else {
            return;
        };
        if event.recurrence.is_some() {
            self.mode = Mode::Choice(ChoiceState {
                message:
                    "This item is recurrent. Delete (s)elected occurrence or (a)ll occurrences?"
                        .into(),
                options: vec![
                    (
                        's',
                        ChoiceAction::DeleteOccurrence {
                            index: key.event_index,
                            occurrence_date: key.occurrence_date,
                        },
                    ),
                    ('a', ChoiceAction::DeleteAll(key.event_index)),
                ],
            });
        } else {
            self.mode = Mode::Choice(ChoiceState {
                message: "Confirm deletion. Delete (s)elected occurrence? Press (s) to confirm."
                    .into(),
                options: vec![('s', ChoiceAction::DeleteAll(key.event_index))],
            });
        }
    }

    fn view_selected(&mut self) {
        let Some(key) = self.selected_occ else {
            return;
        };
        let Some(event) = self.db.event(key.event_index) else {
            return;
        };
        let note = load_event_note(&self.db, event);
        self.mode = Mode::View(ViewState {
            title: event.summary.clone(),
            note,
        });
    }

    fn handle_view_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('Q') => {
                self.mode = Mode::Normal;
            }
            _ => {}
        }
    }

    fn begin_note_edit(&mut self) {
        let Some(key) = self.selected_occ else {
            return;
        };
        let Some(event) = self.db.event(key.event_index) else {
            return;
        };
        let token = notes::event_note_token(event, key.event_index);
        let notes_dir = notes::notes_dir(self.db.path());
        match notes::prepare_note_edit(
            &notes_dir,
            event.description.as_deref(),
            &token,
            key.event_index,
        ) {
            Ok(pending) => self.pending_note = Some(pending),
            Err(err) => self.message = Some(format!("не удалось открыть заметку: {err}")),
        }
    }

    pub fn take_note_edit(&mut self) -> Option<PendingNote> {
        self.pending_note.take()
    }

    pub fn finish_note_edit(&mut self, pending: PendingNote, editor_result: Result<(), String>) {
        if let Err(err) = editor_result {
            self.message = Some(err);
            return;
        }
        let contents = match std::fs::read(&pending.edit_path) {
            Ok(contents) => contents,
            Err(err) => {
                self.message = Some(format!("не удалось прочитать заметку: {err}"));
                return;
            }
        };
        if let Err(err) = notes::save_note(&pending.notes_dir, &pending.token, &contents) {
            self.message = Some(format!("не удалось сохранить заметку: {err}"));
            return;
        }
        let Some(mut event) = self.db.event(pending.event_index).cloned() else {
            return;
        };
        event.description = Some(pending.token.clone());
        match self.db.update(pending.event_index, event) {
            Ok(()) => {
                self.message = None;
                self.refresh_after_mutation(None);
            }
            Err(err) => self.message = Some(err.to_string()),
        }
    }

    fn copy_note_selection(&mut self) {
        let Some(selection) = self.note_selection else {
            return;
        };
        let text = selection.text(&self.note_text);
        if !text.is_empty() {
            self.pending_clipboard = Some(text.to_string());
        }
    }

    pub fn take_clipboard_copy(&mut self) -> Option<String> {
        self.pending_clipboard.take()
    }

    pub fn finish_clipboard_copy(&mut self, result: Result<(), String>) {
        self.message = Some(match result {
            Ok(()) => "Заметка скопирована в буфер обмена".into(),
            Err(err) => err,
        });
    }

    fn start_prompt(&mut self, kind: PromptKind, message: &str, initial: String) {
        let cursor = initial.len();
        self.mode = Mode::Prompt(PromptState {
            message: message.into(),
            input: initial,
            cursor,
            error: None,
            kind,
        });
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) {
        let Mode::Prompt(prompt) = &mut self.mode else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G')) {
            self.mode = Mode::Normal;
            return;
        }
        let backspace = |prompt: &mut PromptState| {
            prompt.error = None;
            if prompt.cursor > 0 {
                let prev = prompt.input[..prompt.cursor]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                prompt.input.remove(prev);
                prompt.cursor = prev;
            }
        };
        let delete = |prompt: &mut PromptState| {
            prompt.error = None;
            if prompt.cursor < prompt.input.len() {
                prompt.input.remove(prompt.cursor);
            }
        };
        let left = |prompt: &mut PromptState| {
            prompt.cursor = prompt.input[..prompt.cursor]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
        };
        let right = |prompt: &mut PromptState| {
            if prompt.cursor < prompt.input.len() {
                prompt.cursor = prompt.input[prompt.cursor..]
                    .char_indices()
                    .nth(1)
                    .map(|(i, _)| prompt.cursor + i)
                    .unwrap_or(prompt.input.len());
            }
        };
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
            }
            KeyCode::Enter => {
                let prompt = match std::mem::replace(&mut self.mode, Mode::Normal) {
                    Mode::Prompt(p) => p,
                    _ => unreachable!(),
                };
                self.submit_prompt(prompt);
            }
            KeyCode::Backspace => backspace(prompt),
            KeyCode::Char('h') | KeyCode::Char('H') if ctrl => backspace(prompt),
            KeyCode::Delete => delete(prompt),
            KeyCode::Char('d') | KeyCode::Char('D') if ctrl => delete(prompt),
            KeyCode::Left => left(prompt),
            KeyCode::Char('b') | KeyCode::Char('B') if ctrl => left(prompt),
            KeyCode::Right => right(prompt),
            KeyCode::Char('f') | KeyCode::Char('F') if ctrl => right(prompt),
            KeyCode::Home => prompt.cursor = 0,
            KeyCode::Char('a') | KeyCode::Char('A') if ctrl => prompt.cursor = 0,
            KeyCode::End => prompt.cursor = prompt.input.len(),
            KeyCode::Char('e') | KeyCode::Char('E') if ctrl => prompt.cursor = prompt.input.len(),
            KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                prompt.error = None;
                prompt.input.drain(..prompt.cursor);
                prompt.cursor = 0;
            }
            KeyCode::Char('k') | KeyCode::Char('K') if ctrl => {
                prompt.error = None;
                prompt.input.truncate(prompt.cursor);
            }
            KeyCode::Char('w') | KeyCode::Char('W') if ctrl => {
                prompt.error = None;
                let prefix = &prompt.input[..prompt.cursor];
                let trimmed = prefix.trim_end_matches(' ');
                let start = trimmed.rfind(' ').map(|i| i + 1).unwrap_or(0);
                prompt.input.replace_range(start..prompt.cursor, "");
                prompt.cursor = start;
            }
            KeyCode::Char(c)
                if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) && !c.is_control() =>
            {
                prompt.input.insert(prompt.cursor, c);
                prompt.cursor += c.len_utf8();
                prompt.error = None;
            }
            _ => {}
        }
    }

    fn submit_prompt(&mut self, prompt: PromptState) {
        let input = prompt.input.clone();
        match prompt.kind.clone() {
            PromptKind::AddStart => {
                if input.trim().is_empty() {
                    let date = self.selected_day;
                    let start = date.and_hms_opt(0, 0, 0).expect("midnight is valid");
                    let end = (date.succ_opt().unwrap_or(date))
                        .and_hms_opt(0, 0, 0)
                        .expect("midnight is valid");
                    self.start_prompt(
                        PromptKind::AddSummary {
                            start,
                            end,
                            all_day: true,
                        },
                        "Enter description:",
                        String::new(),
                    );
                } else {
                    match parse_start(&input, self.selected_day) {
                        Ok(start) => self.start_prompt(
                            PromptKind::AddEnd { start },
                            "Enter end time as date (and/or time) or duration ('?' for input formats):",
                            String::new(),
                        ),
                        Err(err) => self.fail_prompt(prompt, err.to_string()),
                    }
                }
            }
            PromptKind::AddEnd { start } => {
                if input.trim() == "?" {
                    let mut next = prompt;
                    next.input.clear();
                    next.cursor = 0;
                    next.error = Some(
                        "Time: hh:mm (hh: or :mm) or hhmm. Duration: +mm, +hh:mm, +??d??h??m."
                            .into(),
                    );
                    self.mode = Mode::Prompt(next);
                    return;
                }
                match parse_end(&input, start) {
                    Ok(end) => self.start_prompt(
                        PromptKind::AddSummary {
                            start,
                            end,
                            all_day: false,
                        },
                        "Enter description:",
                        String::new(),
                    ),
                    Err(err) => self.fail_prompt(prompt, err.to_string()),
                }
            }
            PromptKind::AddSummary {
                start,
                end,
                all_day,
            } => {
                if input.is_empty() {
                    self.mode = Mode::Normal;
                    return;
                }
                let result = if all_day {
                    let id = self.db.next_event_id();
                    self.db.add(Event::all_day(start.date(), id, input))
                } else {
                    match Event::timed(start, end, input) {
                        Ok(event) => self.db.add(event),
                        Err(err) => Err(err),
                    }
                };
                match result {
                    Ok(index) => {
                        let event = &self.db.events()[index];
                        let first_date = event.start_date();
                        let key = OccKey {
                            event_index: index,
                            occurrence_date: first_date,
                            display_date: first_date,
                        };
                        self.selected_day = first_date;
                        self.selected_occ = Some(key);
                        self.focus = Focus::Events;
                        self.mode = Mode::Normal;
                        self.message = None;
                        self.refresh_after_mutation(Some(key));
                    }
                    Err(err) => self.fail_prompt(prompt, err.to_string()),
                }
            }
            PromptKind::EditSummary { index } => {
                let Some(mut event) = self.db.event(index).cloned() else {
                    self.mode = Mode::Normal;
                    return;
                };
                event.summary = input;
                match self.db.update(index, event) {
                    Ok(()) => {
                        self.mode = Mode::Normal;
                        self.message = None;
                        self.refresh_after_mutation(None);
                    }
                    Err(err) => self.fail_prompt(prompt, err.to_string()),
                }
            }
            PromptKind::EditStart { index } => {
                if input.trim().is_empty() {
                    self.mode = Mode::Normal;
                    return;
                }
                let Some(mut event) = self.db.event(index).cloned() else {
                    self.mode = Mode::Normal;
                    return;
                };
                let new_start = match parse_start_edit(&input, event.start) {
                    Ok(start) => start,
                    Err(err) => {
                        self.fail_prompt(prompt, err.to_string());
                        return;
                    }
                };
                if let Some(rule) = &event.recurrence
                    && !rule.matches(event.start.date(), new_start.date())
                {
                    self.fail_prompt(
                        prompt,
                        format!(
                            "Repetition must begin on start day ({}); any change discarded.",
                            crate::ui::format_date_public(new_start.date())
                        ),
                    );
                    return;
                }
                let old_end = event.end_on_start();
                if new_start > old_end {
                    self.fail_prompt(
                        prompt,
                        "Invalid time: start time must come before end time!".into(),
                    );
                    return;
                }
                event.duration_secs = duration_between(new_start, old_end);
                event.start = new_start;
                match self.db.update(index, event) {
                    Ok(()) => {
                        let key = OccKey {
                            event_index: index,
                            occurrence_date: new_start.date(),
                            display_date: new_start.date(),
                        };
                        self.selected_day = new_start.date();
                        self.focus = Focus::Events;
                        self.mode = Mode::Normal;
                        self.refresh_after_mutation(Some(key));
                    }
                    Err(err) => self.fail_prompt(prompt, err.to_string()),
                }
            }
            PromptKind::EditEnd { index } => {
                let Some(mut event) = self.db.event(index).cloned() else {
                    self.mode = Mode::Normal;
                    return;
                };
                if input.trim().ends_with('?') {
                    let mut next = prompt;
                    next.input = format_edit_dt(event.end_on_start());
                    next.cursor = next.input.len();
                    next.error = Some(
                        "Date: YYYY-MM-DD (and/or time), year or month may be omitted. Time: hh:mm (hh: or :mm) or hhmm. Duration: +mm, +hh:mm, +??d??h??m."
                            .into(),
                    );
                    self.mode = Mode::Prompt(next);
                    return;
                }
                match parse_end(&input, event.start) {
                    Ok(new_end) => {
                        let duration = duration_between(event.start, new_end);
                        if duration < 0 {
                            self.fail_prompt(
                                prompt,
                                "Invalid date: end time must come after start time.".to_string(),
                            );
                            return;
                        }
                        event.duration_secs = duration;
                        match self.db.update(index, event) {
                            Ok(()) => {
                                self.mode = Mode::Normal;
                                self.refresh_after_mutation(None);
                            }
                            Err(err) => self.fail_prompt(prompt, err.to_string()),
                        }
                    }
                    Err(err) => self.fail_prompt(prompt, err.to_string()),
                }
            }
            PromptKind::ImportPath => {
                if input.trim().is_empty() {
                    self.mode = Mode::Normal;
                    return;
                }
                let path = PathBuf::from(input.trim());
                let text = match std::fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(err) => {
                        self.fail_prompt(
                            prompt,
                            format!("Не удалось прочитать {}: {err}", path.display()),
                        );
                        return;
                    }
                };
                match crate::ics::import_into_db(&mut self.db, &text) {
                    Ok(summary) => {
                        self.mode = Mode::Normal;
                        self.marked.clear();
                        self.selected_occ = None;
                        self.message = Some(format!(
                            "Импорт: {} ({} событий, {} пропущено)",
                            path.display(),
                            summary.apps + summary.events,
                            summary.skipped
                        ));
                        self.refresh_after_mutation(None);
                    }
                    Err(err) => self.fail_prompt(prompt, err.to_string()),
                }
            }
            PromptKind::ExportPath { scope } => {
                if input.trim().is_empty() {
                    self.mode = Mode::Normal;
                    return;
                }
                let path = PathBuf::from(input.trim());
                let indices = match scope {
                    ExportUiScope::One(key) => vec![key.event_index],
                    ExportUiScope::Marked(keys) => {
                        let mut set = std::collections::BTreeSet::new();
                        for key in keys {
                            set.insert(key.event_index);
                        }
                        set.into_iter().collect()
                    }
                    ExportUiScope::All => (0..self.db.events().len()).collect(),
                };
                match crate::ics::export_to_file(&mut self.db, &indices, &path) {
                    Ok(()) => {
                        self.mode = Mode::Normal;
                        self.message = Some(format!("Экспортировано событий: {}", indices.len()));
                        self.refresh_after_mutation(None);
                    }
                    Err(err) => self.fail_prompt(prompt, err.to_string()),
                }
            }
            PromptKind::Move { index } => {
                if input.trim().is_empty() {
                    self.mode = Mode::Normal;
                    return;
                }
                let Some(mut event) = self.db.event(index).cloned() else {
                    self.mode = Mode::Normal;
                    return;
                };
                let new_start = match parse_start_edit(&input, event.start) {
                    Ok(start) => start,
                    Err(err) => {
                        self.fail_prompt(prompt, err.to_string());
                        return;
                    }
                };
                if let Some(rule) = &event.recurrence
                    && !rule.matches(event.start.date(), new_start.date())
                {
                    self.fail_prompt(
                        prompt,
                        format!(
                            "Repetition must begin on start day ({}); any change discarded.",
                            crate::ui::format_date_public(new_start.date())
                        ),
                    );
                    return;
                }
                event.start = new_start;
                match self.db.update(index, event) {
                    Ok(()) => {
                        let key = OccKey {
                            event_index: index,
                            occurrence_date: new_start.date(),
                            display_date: new_start.date(),
                        };
                        self.selected_day = new_start.date();
                        self.focus = Focus::Events;
                        self.mode = Mode::Normal;
                        self.refresh_after_mutation(Some(key));
                    }
                    Err(err) => self.fail_prompt(prompt, err.to_string()),
                }
            }
        }
    }

    fn fail_prompt(&mut self, mut prompt: PromptState, error: String) {
        prompt.error = Some(error);
        self.mode = Mode::Prompt(prompt);
    }

    fn handle_choice_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc || key.code == KeyCode::Enter {
            self.mode = Mode::Normal;
            return;
        }
        let KeyCode::Char(c) = key.code else {
            return;
        };
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        let action = match &self.mode {
            Mode::Choice(choice) => choice
                .options
                .iter()
                .find(|(key, _)| *key == c)
                .map(|(_, action)| action.clone()),
            _ => None,
        };
        if let Some(action) = action {
            self.execute_choice(action);
        }
    }

    fn execute_choice(&mut self, action: ChoiceAction) {
        self.mode = Mode::Normal;
        match action {
            ChoiceAction::EditStart(index) => {
                let initial = self
                    .db
                    .event(index)
                    .map(|e| format_edit_dt(e.start))
                    .unwrap_or_default();
                self.start_prompt(
                    PromptKind::EditStart { index },
                    "Enter start date [YYYY-MM-DD] and/or time ([hh:mm] or [hhmm]):",
                    initial,
                )
            }
            ChoiceAction::EditEnd(index) => {
                let initial = self
                    .db
                    .event(index)
                    .map(|e| format_edit_dt(e.end_on_start()))
                    .unwrap_or_default();
                self.start_prompt(
                    PromptKind::EditEnd { index },
                    "Enter end date (and/or time) or duration ('?' for input formats):",
                    initial,
                )
            }
            ChoiceAction::EditSummary(index) => {
                let initial = self
                    .db
                    .event(index)
                    .map(|e| e.summary.clone())
                    .unwrap_or_default();
                self.start_prompt(
                    PromptKind::EditSummary { index },
                    "Enter the new item description:",
                    initial,
                );
            }
            ChoiceAction::EditMove(index) => {
                let initial = self
                    .db
                    .event(index)
                    .map(|e| format_edit_dt(e.start))
                    .unwrap_or_default();
                self.start_prompt(
                    PromptKind::Move { index },
                    "Enter start date [YYYY-MM-DD] and/or time ([hh:mm] or [hhmm]):",
                    initial,
                )
            }
            ChoiceAction::ExportOne => {
                if let Some(key) = self.selected_occ {
                    self.start_prompt(
                        PromptKind::ExportPath {
                            scope: ExportUiScope::One(key),
                        },
                        "Экспорт в ICS (путь к файлу):",
                        "event.ics".into(),
                    );
                } else {
                    self.message = Some("Событие не выбрано".into());
                }
            }
            ChoiceAction::ExportMarked => {
                if self.marked.is_empty() {
                    self.message = Some("Нет отмеченных событий (Space)".into());
                } else {
                    let keys: Vec<OccKey> = self.marked.iter().copied().collect();
                    self.start_prompt(
                        PromptKind::ExportPath {
                            scope: ExportUiScope::Marked(keys),
                        },
                        "Экспорт отмеченных в ICS (путь к файлу):",
                        "events.ics".into(),
                    );
                }
            }
            ChoiceAction::ExportAll => {
                self.start_prompt(
                    PromptKind::ExportPath {
                        scope: ExportUiScope::All,
                    },
                    "Экспорт всех в ICS (путь к файлу):",
                    "events.ics".into(),
                );
            }
            ChoiceAction::DeleteOccurrence {
                index,
                occurrence_date,
            } => {
                let Some(mut event) = self.db.event(index).cloned() else {
                    return;
                };
                if !event.exceptions.contains(&occurrence_date) {
                    event.exceptions.push(occurrence_date);
                }
                if let Err(err) = self.db.update(index, event) {
                    self.message = Some(err.to_string());
                    return;
                }
                self.selected_occ = None;
                self.refresh_after_mutation(None);
            }
            ChoiceAction::DeleteAll(index) => {
                if let Err(err) = self.db.remove(index) {
                    self.message = Some(err.to_string());
                    return;
                }
                self.selected_occ = None;
                self.refresh_after_mutation(None);
            }
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        self.handle_mouse_event(mouse);
        self.sync_note_cache();
    }

    fn handle_mouse_event(&mut self, mouse: MouseEvent) {
        let lay = ui::layout(self.screen);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                if lay.note.width > 0 && contains(lay.note, mouse.column, mouse.row) {
                    let inner = ui::note_inner(lay.note);
                    if inner.width > 0 && inner.height > 0 {
                        let wrapped = ui::wrap_note(&self.note_text, inner.width as usize);
                        let max_scroll = wrapped.lines.len().saturating_sub(inner.height as usize);
                        let current = self.note_scroll.min(max_scroll);
                        self.note_scroll = if mouse.kind == MouseEventKind::ScrollDown {
                            (current + 3).min(max_scroll)
                        } else {
                            current.saturating_sub(3)
                        };
                    }
                    return;
                }
                if contains(lay.list, mouse.column, mouse.row) {
                    let (rows, height) = self.list_rows();
                    if height == 0 {
                        return;
                    }
                    let max_scroll = rows.len().saturating_sub(height);
                    if mouse.kind == MouseEventKind::ScrollDown {
                        self.scroll = (self.scroll + 3).min(max_scroll);
                    } else {
                        self.scroll = self.scroll.saturating_sub(3);
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if !self.note_dragging || lay.note.width == 0 {
                    return;
                }
                let inner = ui::note_inner(lay.note);
                if inner.width == 0 || inner.height == 0 {
                    return;
                }
                let wrapped = ui::wrap_note(&self.note_text, inner.width as usize);
                let max_scroll = wrapped.lines.len().saturating_sub(inner.height as usize);
                let scroll = self.note_scroll.min(max_scroll);
                let row = if mouse.row < inner.y {
                    scroll
                } else {
                    scroll.saturating_add((mouse.row - inner.y) as usize)
                };
                let row = row.min(wrapped.lines.len().saturating_sub(1));
                let col = mouse.column.saturating_sub(inner.x) as usize;
                if let Some(anchor) = ui::note_anchor_at(&wrapped, row, col)
                    && let Some(selection) = self.note_selection.as_mut()
                {
                    selection.cursor = anchor;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.note_dragging {
                    self.note_dragging = false;
                    if let Some(selection) = self.note_selection
                        && selection.anchor == selection.cursor
                    {
                        self.note_selection = None;
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.message = None;
                self.note_selection = None;
                self.note_dragging = false;
                if lay.note.width > 0 && contains(lay.note, mouse.column, mouse.row) {
                    let inner = ui::note_inner(lay.note);
                    if inner.width > 0
                        && inner.height > 0
                        && contains(inner, mouse.column, mouse.row)
                    {
                        let wrapped = ui::wrap_note(&self.note_text, inner.width as usize);
                        let max_scroll = wrapped.lines.len().saturating_sub(inner.height as usize);
                        let scroll = self.note_scroll.min(max_scroll);
                        let row = scroll + (mouse.row - inner.y) as usize;
                        let col = (mouse.column - inner.x) as usize;
                        if let Some(anchor) = ui::note_anchor_at(&wrapped, row, col) {
                            self.note_selection = Some(ui::NoteSelection::new(anchor));
                            self.note_dragging = true;
                        }
                    }
                    return;
                }
                if contains(lay.calendar_header, mouse.column, mouse.row) {
                    self.focus = Focus::Calendar;
                    return;
                }
                if contains(lay.right_header, mouse.column, mouse.row) {
                    self.focus = Focus::Events;
                    return;
                }
                if contains(lay.calendar, mouse.column, mouse.row) {
                    let geom = ui::calendar_geometry(lay.calendar, self.selected_day);
                    if let Some((_, date)) = geom
                        .cells
                        .iter()
                        .find(|(rect, _)| contains(*rect, mouse.column, mouse.row))
                    {
                        self.focus = Focus::Calendar;
                        self.set_selected_day(*date);
                    }
                    return;
                }
                if contains(lay.list, mouse.column, mouse.row) {
                    let row_in_view = (mouse.row - lay.list.y) as usize;
                    let row_idx = self.scroll + row_in_view;
                    let (rows, _) = self.list_rows();
                    let Some(row) = rows.get(row_idx).cloned() else {
                        return;
                    };
                    if row.kind == RowKind::Blank {
                        return;
                    }
                    if let Some(key) = row.occurrence {
                        self.selected_day = key.display_date;
                        self.selected_occ = Some(key);
                        self.focus = Focus::Events;
                        self.ensure_visible();
                    } else {
                        self.focus = Focus::Events;
                        if row.day != self.selected_day {
                            self.set_selected_day(row.day);
                            self.focus = Focus::Events;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn load_event_note(db: &Db, event: &Event) -> String {
    event
        .description
        .as_deref()
        .filter(|token| notes::safe_token(token))
        .and_then(|token| {
            let path = notes::notes_dir(db.path()).join(token);
            std::fs::read(path).ok()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x
        && y >= rect.y
        && x < rect.x.saturating_add(rect.width)
        && y < rect.y.saturating_add(rect.height)
}

fn format_edit_dt(dt: NaiveDateTime) -> String {
    use chrono::{Datelike, Timelike};
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Frequency, ItemKind, Recurrence};
    use chrono::NaiveDate;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn test_app(name: &str) -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rcal-ui-test-{}-{}-{}",
            name,
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("apts");
        let db = Db::open(&path).unwrap();
        let mut app = App::new_on(db, date(2026, 12, 24));
        app.set_screen(80, 24);
        (app, path)
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn ch(app: &mut App, c: char) {
        press(app, KeyCode::Char(c));
    }

    fn text(app: &mut App, s: &str) {
        for c in s.chars() {
            ch(app, c);
        }
    }

    fn ctrl(app: &mut App, c: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn click(app: &mut App, x: u16, y: u16) {
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }

    #[test]
    fn calendar_moves_selection_and_focuses_matching_day() {
        let (mut app, path) = test_app("sync");
        app.db.add_all_day(date(2026, 12, 24), "Сегодня").unwrap();
        app.db.add_all_day(date(2026, 12, 25), "Завтра").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        assert_eq!(app.selected_occ.unwrap().event_index, 0);

        // In the horizontal calendar, Left/Right move between weeks and
        // Up/Down move between weekdays.
        press(&mut app, KeyCode::Left);
        assert_eq!(app.selected_day, date(2026, 12, 17));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.selected_day, date(2026, 12, 24));
        ch(&mut app, 'h');
        assert_eq!(app.selected_day, date(2026, 12, 17));
        ch(&mut app, 'l');
        assert_eq!(app.selected_day, date(2026, 12, 24));

        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected_day, date(2026, 12, 25));
        assert_eq!(app.selected_occ.unwrap().event_index, 1);
        assert_eq!(app.focus, Focus::Calendar);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.selected_day, date(2026, 12, 24));
        ch(&mut app, 'j');
        assert_eq!(app.selected_day, date(2026, 12, 25));
        ch(&mut app, 'k');
        assert_eq!(app.selected_day, date(2026, 12, 24));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected_day, date(2026, 12, 25));

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Events);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.selected_day, date(2026, 12, 24));
        assert_eq!(app.selected_occ.unwrap().event_index, 0);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.selected_day, date(2026, 12, 24));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn month_week_and_today_navigation_work() {
        let (mut app, path) = test_app("nav");
        press(&mut app, KeyCode::Char('m'));
        assert_eq!(app.selected_day, date(2027, 1, 24));
        press(&mut app, KeyCode::Char('M'));
        assert_eq!(app.selected_day, date(2026, 12, 24));
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.selected_day, date(2026, 12, 31));
        ctrl(&mut app, 'g');
        assert_eq!(app.selected_day, date(2026, 12, 24));
        ch(&mut app, 'q');
        assert!(app.quit);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn add_all_day_flow_is_persisted_and_selected() {
        let (mut app, path) = test_app("add-all-day");
        ch(&mut app, 'a');
        assert!(app.mode.is_prompt());
        press(&mut app, KeyCode::Enter);
        assert!(app.mode.is_prompt());
        text(&mut app, "Праздник");
        press(&mut app, KeyCode::Enter);
        assert!(app.mode.is_normal());
        assert_eq!(app.db.events().len(), 1);
        let event = &app.db.events()[0];
        assert_eq!(event.summary, "Праздник");
        assert_eq!(event.kind, ItemKind::AllDay { id: 1 });
        assert_eq!(app.selected_day, date(2026, 12, 24));
        assert_eq!(app.selected_occ.unwrap().event_index, 0);
        assert_eq!(app.focus, Focus::Events);
        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.events().len(), 1);
        assert_eq!(reopened.events()[0].summary, "Праздник");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn add_timed_flow_parses_time_and_end() {
        let (mut app, path) = test_app("add-timed");
        ch(&mut app, 'a');
        text(&mut app, "09:30");
        press(&mut app, KeyCode::Enter);
        text(&mut app, "10:15");
        press(&mut app, KeyCode::Enter);
        text(&mut app, "Встреча");
        press(&mut app, KeyCode::Enter);
        assert!(app.mode.is_normal());
        let event = &app.db.events()[0];
        assert_eq!(event.summary, "Встреча");
        assert_eq!(event.start.time().to_string(), "09:30:00");
        assert_eq!(event.end_on_start().time().to_string(), "10:15:00");
        assert_eq!(event.duration_secs, 45 * 60);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn prompt_editing_is_unicode_character_aware() {
        let (mut app, path) = test_app("unicode");
        ch(&mut app, 'a');
        text(&mut app, "Ёж");
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Left);
        text(&mut app, "е");
        let Mode::Prompt(prompt) = &app.mode else {
            panic!("prompt expected");
        };
        assert_eq!(prompt.input, "еЁ");
        press(&mut app, KeyCode::Esc);
        assert!(app.mode.is_normal());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn invalid_start_stays_in_prompt_with_error() {
        let (mut app, path) = test_app("invalid");
        ch(&mut app, 'a');
        text(&mut app, "99:99");
        press(&mut app, KeyCode::Enter);
        let Mode::Prompt(prompt) = &app.mode else {
            panic!("prompt expected");
        };
        assert!(prompt.error.is_some());
        assert_eq!(prompt.input, "99:99");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn edit_description_and_delete_confirm() {
        let (mut app, path) = test_app("edit-delete");
        app.db.add_all_day(date(2026, 12, 24), "Старое").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        ch(&mut app, 'e');
        assert!(app.mode.is_normal(), "edit only works in the events panel");
        press(&mut app, KeyCode::Tab);
        ch(&mut app, 'e');
        for _ in 0.."Старое".chars().count() {
            press(&mut app, KeyCode::Backspace);
        }
        text(&mut app, "Новое");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.db.events()[0].summary, "Новое");
        ch(&mut app, 'd');
        assert!(app.mode.is_choice());
        ch(&mut app, 's');
        assert!(app.db.events().is_empty());
        assert!(app.mode.is_normal());
        assert!(app.selected_occ.is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn deleting_one_recurring_occurrence_adds_exception() {
        let (mut app, path) = test_app("delete-recurring");
        use chrono::Duration;
        let start = date(2026, 12, 24).and_hms_opt(9, 0, 0).unwrap();
        let mut event = Event::timed_with_duration(start, 3600, "Ежедневно");
        event.recurrence = Some(Recurrence {
            frequency: Frequency::Daily,
            interval: 1,
            until: None,
            by_month: vec![],
            by_month_day: vec![],
            by_week_day: vec![],
        });
        app.db.add(event).unwrap();
        app.set_selected_day(date(2026, 12, 24));
        press(&mut app, KeyCode::Tab);
        ch(&mut app, 'd');
        ch(&mut app, 's');
        let event = &app.db.events()[0];
        assert_eq!(event.exceptions, vec![date(2026, 12, 24)]);
        assert!(app.db.occurrences_on_day(date(2026, 12, 24)).is_empty());
        assert_eq!(
            app.db
                .occurrences_on_day(date(2026, 12, 24) + Duration::days(1))
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn mouse_clicks_calendar_and_headers() {
        let (mut app, path) = test_app("mouse-calendar");
        let lay = ui::layout(app.screen);
        let geom = ui::calendar_geometry(lay.calendar, app.selected_day);
        let (rect, _target) = geom
            .cells
            .iter()
            .find(|(_, d)| *d == date(2026, 12, 31))
            .copied()
            .unwrap();
        click(&mut app, rect.x + 1, rect.y);
        assert_eq!(app.selected_day, date(2026, 12, 31));
        assert_eq!(app.focus, Focus::Calendar);

        click(&mut app, lay.right_header.x + 2, lay.right_header.y);
        assert_eq!(app.focus, Focus::Events);
        click(&mut app, lay.calendar_header.x + 2, lay.calendar_header.y);
        assert_eq!(app.focus, Focus::Calendar);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn mouse_clicks_event_and_wheel_scrolls() {
        let (mut app, path) = test_app("mouse-list");
        for offset in 0..20 {
            app.db
                .add_all_day(
                    date(2026, 12, 24) + chrono::Duration::days(offset),
                    format!("День {offset}"),
                )
                .unwrap();
        }
        app.set_selected_day(date(2026, 12, 24));
        let lay = ui::layout(app.screen);
        let rows = ui::build_rows(&app.db, app.selected_day, app.selected_occ, lay.list.width);
        let target = rows
            .iter()
            .enumerate()
            .find(|(_, row)| {
                row.occurrence
                    .is_some_and(|k| k.display_date == date(2026, 12, 26))
            })
            .unwrap();
        let target_key = target.1.occurrence.unwrap();
        let visible_row = target.0 - app.scroll;
        assert!(visible_row < lay.list.height as usize);
        click(&mut app, lay.list.x + 2, lay.list.y + visible_row as u16);
        assert_eq!(app.selected_day, target_key.display_date);
        assert_eq!(app.selected_occ, Some(target_key));
        assert_eq!(app.focus, Focus::Events);
        let before = app.scroll;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: lay.list.x + 2,
            row: lay.list.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.scroll > before);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn add_with_empty_summary_is_cancelled_like_calcurse() {
        let (mut app, path) = test_app("add-empty");
        ch(&mut app, 'a');
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert!(app.mode.is_normal());
        assert!(app.db.events().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn edit_start_keeps_end_fixed_and_rejects_start_after_end() {
        let (mut app, path) = test_app("edit-start");
        app.db
            .add_timed(
                date(2026, 12, 24).and_hms_opt(9, 0, 0).unwrap(),
                date(2026, 12, 24).and_hms_opt(10, 30, 0).unwrap(),
                "Встреча",
            )
            .unwrap();
        app.set_selected_day(date(2026, 12, 24));
        press(&mut app, KeyCode::Tab);
        ch(&mut app, 'e');
        ch(&mut app, '1');
        ctrl(&mut app, 'u');
        text(&mut app, "08:30");
        press(&mut app, KeyCode::Enter);
        assert!(app.mode.is_normal());
        let event = &app.db.events()[0];
        assert_eq!(event.start.time().to_string(), "08:30:00");
        assert_eq!(event.end_on_start().time().to_string(), "10:30:00");
        assert_eq!(event.duration_secs, 2 * 3600);

        ch(&mut app, 'e');
        ch(&mut app, '1');
        ctrl(&mut app, 'u');
        text(&mut app, "11:00");
        press(&mut app, KeyCode::Enter);
        let Mode::Prompt(prompt) = &app.mode else {
            panic!("prompt expected");
        };
        assert!(prompt.error.as_deref().unwrap().contains("start time"));
        assert_eq!(app.db.events()[0].start.time().to_string(), "08:30:00");
        press(&mut app, KeyCode::Esc);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn edit_move_preserves_duration_and_updates_selection() {
        let (mut app, path) = test_app("edit-move");
        app.db
            .add_timed(
                date(2026, 12, 24).and_hms_opt(9, 0, 0).unwrap(),
                date(2026, 12, 24).and_hms_opt(10, 0, 0).unwrap(),
                "Встреча",
            )
            .unwrap();
        app.set_selected_day(date(2026, 12, 24));
        press(&mut app, KeyCode::Tab);
        ch(&mut app, 'e');
        ch(&mut app, '4');
        ctrl(&mut app, 'u');
        text(&mut app, "2026-12-25");
        press(&mut app, KeyCode::Enter);
        assert!(app.mode.is_normal());
        let event = &app.db.events()[0];
        assert_eq!(event.start.date(), date(2026, 12, 25));
        assert_eq!(event.start.time().to_string(), "09:00:00");
        assert_eq!(event.duration_secs, 3600);
        assert_eq!(app.selected_day, date(2026, 12, 25));
        assert_eq!(app.selected_occ.unwrap().display_date, date(2026, 12, 25));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn prompt_supports_calcurse_line_editing_keys() {
        let (mut app, path) = test_app("prompt-keys");
        ch(&mut app, 'a');
        text(&mut app, "09:30");
        ctrl(&mut app, 'a');
        ch(&mut app, '1');
        assert_eq!(prompt_input(&app), "109:30");
        ctrl(&mut app, 'e');
        text(&mut app, " x");
        ctrl(&mut app, 'w');
        assert_eq!(prompt_input(&app), "109:30 ");
        ctrl(&mut app, 'k');
        assert_eq!(prompt_input(&app), "109:30 ");
        ctrl(&mut app, 'a');
        ctrl(&mut app, 'k');
        assert_eq!(prompt_input(&app), "");
        text(&mut app, "12:00");
        ctrl(&mut app, 'u');
        assert_eq!(prompt_input(&app), "");
        press(&mut app, KeyCode::Esc);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn prompt_input(app: &App) -> String {
        match &app.mode {
            Mode::Prompt(p) => p.input.clone(),
            _ => panic!("prompt expected"),
        }
    }

    #[test]
    fn events_panel_shares_calendar_date_navigation() {
        let (mut app, path) = test_app("events-nav");
        app.db.add_all_day(date(2026, 12, 24), "Сегодня").unwrap();
        app.db.add_all_day(date(2026, 12, 31), "Неделя").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Events);
        ch(&mut app, 'w');
        assert_eq!(app.selected_day, date(2026, 12, 31));
        assert_eq!(app.selected_occ.unwrap().display_date, date(2026, 12, 31));
        ctrl(&mut app, 'g');
        assert_eq!(app.selected_day, date(2026, 12, 24));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn edit_note_saves_file_named_by_event_id_and_updates_apts() {
        let (mut app, path) = test_app("note-edit");
        app.db.add_all_day(date(2026, 12, 24), "Событие").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Events);

        ch(&mut app, 'n');
        let pending = app.take_note_edit().expect("note edit request");
        assert_eq!(pending.token, "1");
        let notes_dir = path.parent().unwrap().join("notes");
        assert_eq!(pending.target_path(), notes_dir.join("1"));
        std::fs::write(&pending.edit_path, "текст заметки").unwrap();
        let edit_path = pending.edit_path.clone();
        app.finish_note_edit(pending, Ok(()));

        assert!(!edit_path.exists());
        assert_eq!(
            std::fs::read_to_string(notes_dir.join("1")).unwrap(),
            "текст заметки"
        );
        assert_eq!(app.db.events()[0].description.as_deref(), Some("1"));
        let apts = std::fs::read_to_string(&path).unwrap();
        assert!(apts.contains(">1 Событие"), "{apts}");

        ch(&mut app, 'n');
        let pending = app.take_note_edit().expect("note edit request");
        assert_eq!(
            std::fs::read_to_string(&pending.edit_path).unwrap(),
            "текст заметки"
        );
        let edit_path = pending.edit_path.clone();
        app.finish_note_edit(pending, Err("редактор завершился с ошибкой".into()));
        assert!(!edit_path.exists());
        assert_eq!(app.db.events()[0].description.as_deref(), Some("1"));
        assert_eq!(
            std::fs::read_to_string(notes_dir.join("1")).unwrap(),
            "текст заметки"
        );
        assert!(app.message.as_deref().unwrap().contains("ошибкой"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn note_edit_requires_events_panel_focus() {
        let (mut app, path) = test_app("note-focus");
        app.db.add_all_day(date(2026, 12, 24), "Событие").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        ch(&mut app, 'n');
        assert!(app.take_note_edit().is_none());
        assert!(app.db.events()[0].description.is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn view_opens_popup_with_event_note_and_closes() {
        let (mut app, path) = test_app("view-note");
        let mut event = Event::all_day(date(2026, 12, 24), 1, "Заголовок");
        event.description = Some("1".into());
        app.db.add(event).unwrap();
        let notes = path.parent().unwrap().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("1"), "Текст заметки").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        press(&mut app, KeyCode::Tab);

        press(&mut app, KeyCode::Enter);
        match &app.mode {
            Mode::View(view) => {
                assert_eq!(view.title, "Заголовок");
                assert_eq!(view.note, "Текст заметки");
            }
            _ => panic!("view popup expected"),
        }
        ch(&mut app, 'q');
        assert!(!app.quit);
        assert!(app.mode.is_normal());

        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));
        press(&mut app, KeyCode::Esc);
        assert!(app.mode.is_normal());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ui_space_marks_events_and_export_marked_writes_ics() {
        let (mut app, path) = test_app("marked-export");
        app.db.add_all_day(date(2026, 12, 24), "Первый").unwrap();
        app.db.add_all_day(date(2026, 12, 25), "Второй").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        press(&mut app, KeyCode::Tab);
        ch(&mut app, ' ');
        let first = app.selected_occ.unwrap();
        assert!(app.marked.contains(&first));
        press(&mut app, KeyCode::Down);
        ch(&mut app, ' ');
        let second = app.selected_occ.unwrap();
        assert_ne!(first, second);
        assert_eq!(app.marked.len(), 2);

        let rows = ui::build_rows_marked(
            &app.db,
            app.selected_day,
            app.selected_occ,
            app.screen.width - 23,
            &app.marked,
        );
        assert!(
            rows.iter()
                .any(|r| r.text.contains("✓") && r.text.contains("Второй"))
        );

        ch(&mut app, 'x');
        assert!(app.mode.is_choice());
        ch(&mut app, 'm');
        assert!(app.mode.is_prompt());
        ctrl(&mut app, 'u');
        let out = path.parent().unwrap().join("marked.ics");
        text(&mut app, out.to_str().unwrap());
        press(&mut app, KeyCode::Enter);
        assert!(app.mode.is_normal());
        let exported = std::fs::read_to_string(&out).unwrap();
        assert_eq!(exported.matches("BEGIN:VEVENT").count(), 2);
        assert!(exported.contains("SUMMARY:Первый"));
        assert!(exported.contains("SUMMARY:Второй"));
        assert!(exported.contains("UID:"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ui_import_key_adds_events_and_reports_result() {
        let (mut app, path) = test_app("import-ui");
        let ics = path.parent().unwrap().join("import.ics");
        std::fs::write(
            &ics,
            "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nDTSTART:20261224T090000\nDURATION:PT1H\nSUMMARY:Импорт\nEND:VEVENT\nEND:VCALENDAR\n",
        )
        .unwrap();
        ch(&mut app, 'i');
        assert!(app.mode.is_prompt());
        text(&mut app, ics.to_str().unwrap());
        press(&mut app, KeyCode::Enter);
        assert!(app.mode.is_normal());
        assert_eq!(app.db.events().len(), 1);
        assert_eq!(app.db.events()[0].summary, "Импорт");
        assert!(app.message.as_deref().unwrap().contains("Импорт"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ui_export_all_and_single_scope_work() {
        let (mut app, path) = test_app("export-scope");
        app.db.add_all_day(date(2026, 12, 24), "Один").unwrap();
        app.db.add_all_day(date(2026, 12, 25), "Два").unwrap();
        app.set_selected_day(date(2026, 12, 24));
        press(&mut app, KeyCode::Tab);

        ch(&mut app, 'x');
        ch(&mut app, '1');
        assert!(app.mode.is_prompt());
        ctrl(&mut app, 'u');
        let single = path.parent().unwrap().join("single.ics");
        text(&mut app, single.to_str().unwrap());
        press(&mut app, KeyCode::Enter);
        let single_text = std::fs::read_to_string(&single).unwrap();
        assert_eq!(single_text.matches("BEGIN:VEVENT").count(), 1);
        assert!(single_text.contains("SUMMARY:Один"));

        ch(&mut app, 'x');
        ch(&mut app, 'a');
        ctrl(&mut app, 'u');
        let all = path.parent().unwrap().join("all.ics");
        text(&mut app, all.to_str().unwrap());
        press(&mut app, KeyCode::Enter);
        let all_text = std::fs::read_to_string(&all).unwrap();
        assert_eq!(all_text.matches("BEGIN:VEVENT").count(), 2);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn note_cell(app: &App, byte_offset: usize) -> (u16, u16) {
        let lay = ui::layout(app.screen);
        let inner = ui::note_inner(lay.note);
        assert!(inner.width > 0 && inner.height > 0);
        let wrapped = ui::wrap_note(&app.note_text, inner.width as usize);
        for (row, line) in wrapped.lines.iter().enumerate() {
            let mut col = 0u16;
            for glyph in &line.glyphs {
                if byte_offset >= glyph.source_start && byte_offset < glyph.source_end {
                    return (inner.x + col, inner.y + row as u16);
                }
                col += glyph.width as u16;
            }
        }
        panic!("byte offset {byte_offset} is not visible in the note panel");
    }

    fn mouse_event(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn note_mouse_selection_copies_exact_text_and_handles_ctrl_c_variants() {
        let (mut app, path) = test_app("note-copy");
        let mut event = Event::all_day(date(2026, 12, 24), 1, "Событие");
        event.description = Some("1".into());
        app.db.add(event).unwrap();
        let notes = path.parent().unwrap().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let note = "Первая строка\nВторая строка";
        std::fs::write(notes.join("1"), note).unwrap();
        app.set_screen(80, 24);
        app.set_selected_day(date(2026, 12, 24));
        app.focus = Focus::Events;
        assert_eq!(app.note_text, note);

        let start_byte = note.find("Первая").unwrap();
        let end_byte = note.find("Вторая").unwrap() + "Вторая".len();
        let (sx, sy) = note_cell(&app, start_byte);
        let (ex, ey) = note_cell(&app, end_byte - 1);
        app.handle_mouse(mouse_event(MouseEventKind::Down(MouseButton::Left), sx, sy));
        app.handle_mouse(mouse_event(MouseEventKind::Drag(MouseButton::Left), ex, ey));
        app.handle_mouse(mouse_event(MouseEventKind::Up(MouseButton::Left), ex, ey));
        assert!(app.note_selection.is_some());

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            app.take_clipboard_copy().as_deref(),
            Some("Первая строка\nВторая")
        );
        assert_eq!(app.take_clipboard_copy(), None);

        app.handle_key(KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(
            app.take_clipboard_copy().as_deref(),
            Some("Первая строка\nВторая")
        );

        app.set_screen(71, 24);
        assert!(app.note_selection.is_none());
        assert_eq!(app.note_scroll, 0);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn note_click_without_drag_clears_selection_and_copy_is_noop() {
        let (mut app, path) = test_app("note-click");
        let mut event = Event::all_day(date(2026, 12, 24), 1, "Событие");
        event.description = Some("1".into());
        app.db.add(event).unwrap();
        let notes = path.parent().unwrap().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("1"), "Текст заметки").unwrap();
        app.set_screen(80, 24);
        app.set_selected_day(date(2026, 12, 24));
        let (x, y) = note_cell(&app, 0);
        app.handle_mouse(mouse_event(MouseEventKind::Down(MouseButton::Left), x, y));
        app.handle_mouse(mouse_event(MouseEventKind::Up(MouseButton::Left), x, y));
        assert!(app.note_selection.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.take_clipboard_copy(), None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn note_wheel_scrolls_only_note_panel() {
        let (mut app, path) = test_app("note-scroll");
        let mut event = Event::all_day(date(2026, 12, 24), 1, "Событие");
        event.description = Some("1".into());
        app.db.add(event).unwrap();
        let notes = path.parent().unwrap().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let long_note = (1..=40)
            .map(|line| format!("Строка {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(notes.join("1"), long_note).unwrap();
        app.set_screen(80, 12);
        app.set_selected_day(date(2026, 12, 24));
        let lay = ui::layout(app.screen);
        let inner = ui::note_inner(lay.note);
        let (x, y) = (inner.x, inner.y);
        app.handle_mouse(mouse_event(MouseEventKind::ScrollDown, x, y));
        app.handle_mouse(mouse_event(MouseEventKind::ScrollDown, x, y));
        assert!(app.note_scroll > 0);
        assert_eq!(app.scroll, 0);
        let before = app.note_scroll;
        app.handle_mouse(mouse_event(MouseEventKind::ScrollUp, x, y));
        assert!(app.note_scroll < before);
        assert_eq!(app.scroll, 0);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
