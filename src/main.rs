use std::io::{self, Stdout};

use anyhow::Result;
use crossterm::cursor;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;

use rcal::app::App;
use rcal::db::Db;
use rcal::ui;

struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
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
                Ok(Self { terminal })
            }
            Err(err) => {
                restore_terminal();
                Err(err.into())
            }
        }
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
    if let Err(err) = run() {
        eprintln!("rcal: {err:#}");
        std::process::exit(1);
    }
}
