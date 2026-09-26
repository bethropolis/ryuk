use std::time::Duration;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};

use ryuk_storage::StoragePaths;

use crate::control::detach;
use crate::error::TuiError;
use crate::model::{DEFAULT_POINTS, LedgerView, MAX_POINTS, load_ledger, reload_selected};
use crate::ui;

const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    FocusNext,
    SelectPrevious,
    SelectNext,
    Reload,
    Detach,
    ZoomIn,
    ZoomOut,
}

pub fn action_for(key: &KeyEvent) -> Option<Action> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => Some(Action::Quit),
        KeyCode::Tab => Some(Action::FocusNext),
        KeyCode::Up | KeyCode::Char('k') => Some(Action::SelectPrevious),
        KeyCode::Down | KeyCode::Char('j') => Some(Action::SelectNext),
        KeyCode::Char('r') => Some(Action::Reload),
        KeyCode::Char('d') => Some(Action::Detach),
        KeyCode::Char('z') | KeyCode::Char('+') => Some(Action::ZoomIn),
        KeyCode::Char('-') => Some(Action::ZoomOut),
        _ => None,
    }
}

pub fn run_catalog(limit: Option<usize>, clock_ticks_per_second: u64) -> Result<(), TuiError> {
    let mut app = App::new(limit, clock_ticks_per_second)?;
    let mut terminal = ratatui::init();
    let result = app.run(&mut terminal);
    ratatui::restore();
    result
}

struct App {
    paths: StoragePaths,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
    view: LedgerView,
}

impl App {
    fn new(limit: Option<usize>, clock_ticks_per_second: u64) -> Result<Self, TuiError> {
        let paths = StoragePaths::from_environment();
        let view = load_ledger(&paths, None, limit, clock_ticks_per_second)?;
        Ok(Self {
            paths,
            limit,
            clock_ticks_per_second,
            view,
        })
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<(), TuiError> {
        loop {
            terminal.draw(|frame| ui::render(frame, &self.view))?;
            let Some(action) = next_action()? else {
                continue;
            };
            match action {
                Action::Quit => return Ok(()),
                action => self.apply(action)?,
            }
        }
    }

    fn apply(&mut self, action: Action) -> Result<(), TuiError> {
        match action {
            Action::Quit => {}
            Action::FocusNext => self.view.focus = self.view.focus.next(),
            Action::SelectPrevious => {
                if self.view.selected > 0 {
                    self.view.selected -= 1;
                    self.reload()?;
                }
            }
            Action::SelectNext => {
                if self.view.selected + 1 < self.view.sessions.len() {
                    self.view.selected += 1;
                    self.reload()?;
                }
            }
            Action::Reload => self.reload()?,
            Action::Detach => self.detach_selected()?,
            Action::ZoomIn => {
                let current = self.limit.unwrap_or(DEFAULT_POINTS);
                self.limit = Some(current.saturating_mul(2).clamp(1, MAX_POINTS));
                self.reload()?;
            }
            Action::ZoomOut => {
                let current = self.limit.unwrap_or(DEFAULT_POINTS);
                self.limit = Some((current / 2).clamp(1, MAX_POINTS));
                self.reload()?;
            }
        }
        Ok(())
    }

    fn reload(&mut self) -> Result<(), TuiError> {
        let selected = self.view.selected;
        let focus = self.view.focus;
        self.view = reload_selected(
            &self.paths,
            selected,
            focus,
            self.limit,
            self.clock_ticks_per_second,
        )?;
        Ok(())
    }

    fn detach_selected(&mut self) -> Result<(), TuiError> {
        let Some(item) = self.view.sessions.get(self.view.selected) else {
            return Ok(());
        };
        if !item.live {
            return Ok(());
        }
        let _ = detach(item.meta.pid);
        self.reload()
    }
}

fn next_action() -> Result<Option<Action>, TuiError> {
    if !event::poll(POLL_INTERVAL)? {
        return Ok(None);
    }
    let Event::Key(key) = event::read()? else {
        return Ok(None);
    };
    Ok(action_for(&key))
}
