//! Terminal ownership: raw mode, mouse capture, and panic restoration.

use std::sync::Once;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;

use crate::error::TuiError;

/// Owns the terminal from init to restore, including on panic.
///
/// `Drop` runs during unwinding, so a panic anywhere in the viewer still
/// leaves the terminal usable: mouse capture off, keyboard enhancements
/// popped, alternate screen and raw mode restored.
pub(crate) struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    pub(crate) fn init() -> Result<(DefaultTerminal, Self), TuiError> {
        let terminal = ratatui::try_init()?;
        let mut guard = Self { active: true };
        if let Err(error) = guard.enable_mouse() {
            guard.restore();
            return Err(error);
        }
        Ok((terminal, guard))
    }

    fn enable_mouse(&self) -> Result<(), TuiError> {
        let mut stdout = std::io::stdout();
        // Best-effort enhancements: terminals that do not speak them ignore
        // the request, and every binding keeps its plain-key fallback.
        let _ = execute!(
            stdout,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        );
        execute!(stdout, EnableMouseCapture)?;
        Ok(())
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut stdout = std::io::stdout();
        let _ = execute!(stdout, DisableMouseCapture);
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
        let _ = ratatui::try_restore();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

static PANIC_RESTORE: Once = Once::new();

/// Restore the terminal even if the viewer panics.
///
/// Chains the previous hook: restore best-effort first (never panicking
/// inside the hook), then report the panic as before.
pub(crate) fn install_panic_restore() {
    PANIC_RESTORE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = std::panic::catch_unwind(|| {
                let mut stdout = std::io::stdout();
                let _ = execute!(stdout, DisableMouseCapture);
                let _ = execute!(stdout, PopKeyboardEnhancementFlags);
                let _ = ratatui::try_restore();
            });
            previous(info);
        }));
    });
}
