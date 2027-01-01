//! Shared terminal UI utilities for Foundry.

use crossterm::{
    cursor::Show,
    event::DisableMouseCapture,
    execute,
    terminal::{LeaveAlternateScreen, disable_raw_mode},
};
use std::{
    env,
    io::{IsTerminal, stdin, stdout},
    panic::{set_hook, take_hook},
    sync::Arc,
};

/// The resolved mode for a requested TUI run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TuiMode {
    /// The process can open an interactive TUI.
    Interactive,
    /// The process should use a line-oriented fallback.
    Fallback(TuiFallbackReason),
}

impl TuiMode {
    /// Returns whether the mode can run an interactive TUI.
    pub const fn is_interactive(self) -> bool {
        matches!(self, Self::Interactive)
    }
}

/// Why an interactive TUI should not be opened.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TuiFallbackReason {
    /// Foundry is running in a CI environment.
    Ci,
    /// Standard input is not connected to a terminal.
    StdinNotTerminal,
    /// Standard output is not connected to a terminal.
    StdoutNotTerminal,
}

impl TuiFallbackReason {
    /// Returns a short stable description of the fallback reason.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ci => "running in CI",
            Self::StdinNotTerminal => "stdin is not a terminal",
            Self::StdoutNotTerminal => "stdout is not a terminal",
        }
    }
}

/// Runtime environment details used to decide whether a TUI can run interactively.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TuiEnvironment {
    /// Whether standard input is connected to a terminal.
    pub stdin_is_terminal: bool,
    /// Whether standard output is connected to a terminal.
    pub stdout_is_terminal: bool,
    /// Whether Foundry appears to be running in CI.
    pub is_ci: bool,
}

impl TuiEnvironment {
    /// Creates a new environment descriptor.
    pub const fn new(stdin_is_terminal: bool, stdout_is_terminal: bool, is_ci: bool) -> Self {
        Self { stdin_is_terminal, stdout_is_terminal, is_ci }
    }

    /// Detects the current process environment.
    pub fn detect() -> Self {
        Self::new(stdin().is_terminal(), stdout().is_terminal(), env::var_os("CI").is_some())
    }

    /// Resolves the TUI mode for this environment.
    pub const fn mode(self) -> TuiMode {
        if self.is_ci {
            TuiMode::Fallback(TuiFallbackReason::Ci)
        } else if !self.stdin_is_terminal {
            TuiMode::Fallback(TuiFallbackReason::StdinNotTerminal)
        } else if !self.stdout_is_terminal {
            TuiMode::Fallback(TuiFallbackReason::StdoutNotTerminal)
        } else {
            TuiMode::Interactive
        }
    }
}

/// Detects whether a requested TUI should run interactively or fall back to line output.
pub fn tui_mode() -> TuiMode {
    TuiEnvironment::detect().mode()
}

/// Runs a closure that sets up its own raw-mode alternate screen, restoring the terminal before a
/// panic message is displayed.
///
/// Release builds abort on panic, so the closure's own cleanup on drop never runs.
pub fn restore_terminal_on_panic<T>(f: impl FnOnce() -> T) -> T {
    let previous = Arc::new(take_hook());
    let hook = previous.clone();
    set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen, DisableMouseCapture, Show);
        (hook)(info)
    }));
    let output = f();
    drop(take_hook());
    // The previous hook is still shared only if the closure kept this hook elsewhere.
    if let Ok(previous) = Arc::try_unwrap(previous) {
        set_hook(previous);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{TuiEnvironment, TuiFallbackReason, TuiMode};

    #[test]
    fn detects_interactive_mode() {
        let env = TuiEnvironment::new(true, true, false);

        assert_eq!(env.mode(), TuiMode::Interactive);
        assert!(env.mode().is_interactive());
    }

    #[test]
    fn ci_forces_fallback() {
        let env = TuiEnvironment::new(true, true, true);

        assert_eq!(env.mode(), TuiMode::Fallback(TuiFallbackReason::Ci));
        assert!(!env.mode().is_interactive());
    }

    #[test]
    fn stdin_must_be_terminal() {
        let env = TuiEnvironment::new(false, true, false);

        assert_eq!(env.mode(), TuiMode::Fallback(TuiFallbackReason::StdinNotTerminal));
    }

    #[test]
    fn stdout_must_be_terminal() {
        let env = TuiEnvironment::new(true, false, false);

        assert_eq!(env.mode(), TuiMode::Fallback(TuiFallbackReason::StdoutNotTerminal));
    }

    #[test]
    fn ci_reason_takes_precedence() {
        let env = TuiEnvironment::new(false, false, true);

        assert_eq!(env.mode(), TuiMode::Fallback(TuiFallbackReason::Ci));
    }

    #[test]
    fn fallback_reasons_have_stable_descriptions() {
        assert_eq!(TuiFallbackReason::Ci.as_str(), "running in CI");
        assert_eq!(TuiFallbackReason::StdinNotTerminal.as_str(), "stdin is not a terminal");
        assert_eq!(TuiFallbackReason::StdoutNotTerminal.as_str(), "stdout is not a terminal");
    }
}
