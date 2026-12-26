use std::io::{self, Stdout};

use anyhow::Result;
use crossterm::cursor;
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;

mod app;
mod apts;
mod caldav;
mod cli;
mod clipboard;
mod config;
mod db;
mod ics;
mod input;
mod meta;
mod model;
mod next;
mod notes;
mod recurrence;
mod ui;

use app::App;
use caldav as cd;
use cli as cl;
use clipboard as cb;
use db::Db;
use notes as nt;
use ui as uui;

struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    active: bool,
}

impl TerminalSession {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        if let Err(err) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            cursor::Hide
        ) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        match Terminal::new(CrosstermBackend::new(io::stdout())) {
            Ok(mut terminal) => {
                if let Err(err) = terminal.clear() {
                    restore_terminal();
                    return Err(err.into());
                }
                Ok(Self {
                    terminal,
                    active: true,
                })
            }
            Err(err) => {
                restore_terminal();
                Err(err.into())
            }
        }
    }

    fn suspend(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        execute!(
            self.terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            cursor::Show
        )?;
        disable_raw_mode()?;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if self.active {
            return Ok(());
        }
        enable_raw_mode()?;
        if let Err(err) = execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableMouseCapture,
            cursor::Hide
        ) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        self.active = true;
        self.terminal.clear()?;
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = execute!(
            self.terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            cursor::Show
        );
        let _ = self.terminal.show_cursor();
        let _ = disable_raw_mode();
    }
}

fn restore_terminal() {
    let _ = execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        cursor::Show
    );
    let _ = disable_raw_mode();
}

fn run() -> Result<()> {
    let db = Db::open_default()?;
    let mut app = App::new(db);
    let mut session = TerminalSession::enter()?;
    let size = session.terminal.size()?;
    app.set_screen(size.width, size.height);

    loop {
        if let Some(text) = app.take_clipboard_copy() {
            let result = cb::copy_text(&text)
                .map(|_| ())
                .map_err(|err| format!("не удалось скопировать: {err}"));
            app.finish_clipboard_copy(result);
        }
        if app.take_sync_request() {
            let sync_result = match session.suspend() {
                Ok(()) => cd::sync_default_logged(&mut app.db, cd::SyncLog::stderr())
                    .map_err(|err| format!("{err:#}")),
                Err(err) => Err(format!("не удалось приостановить интерфейс: {err}")),
            };
            let result = match session.resume() {
                Ok(()) => sync_result,
                Err(err) => Err(format!("не удалось вернуть терминал: {err}")),
            };
            app.finish_sync(result);
            continue;
        }
        if let Some(pending) = app.take_note_edit() {
            let editor_result = match session.suspend() {
                Ok(()) => nt::run_editor(&pending.edit_path),
                Err(err) => Err(format!("не удалось приостановить интерфейс: {err}")),
            };
            let result = match session.resume() {
                Ok(()) => editor_result,
                Err(err) => Err(format!("не удалось вернуть терминал: {err}")),
            };
            app.finish_note_edit(pending, result);
            continue;
        }
        session.terminal.draw(|frame| ui::render(frame, &app))?;
        if app.quit {
            break;
        }
        match event::read()? {
            Event::Key(key) => app.handle_key(key),
            Event::Mouse(mouse) => app.handle_mouse(mouse),
            Event::Resize(width, height) => {
                app.set_screen(width, height);
                session.terminal.resize(Rect::new(0, 0, width, height))?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = cl::parse_args(&args).and_then(|command| match command {
        cl::Command::Tui => run(),
        other => cl::run_command(other),
    });
    if let Err(err) = result {
        eprintln!("rcal: {}", uui::sanitize_line(&format!("{err:#}")));
        std::process::exit(1);
    }
}
