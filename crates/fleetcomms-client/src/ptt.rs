//! Push-to-talk input for the command-line stage.
//!
//! This reads the terminal, so it only works while the terminal has focus.
//! Build step 3 replaces it with Raw Input (`RIDEV_INPUTSINK`) and HID so PTT
//! works while Star Citizen has focus, including VIRPIL buttons beyond 32.
//!
//! Windows consoles report key releases, so PTT is hold-to-talk there. Other
//! terminals usually only report presses; then the key toggles transmit.

use anyhow::{Result, bail};
use crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{execute, terminal};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    TalkStart,
    TalkStop,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Hold,
    Toggle,
}

pub fn parse_key(s: &str) -> Result<KeyCode> {
    let lower = s.to_ascii_lowercase();
    Ok(match lower.as_str() {
        "space" => KeyCode::Char(' '),
        "tab" => KeyCode::Tab,
        "enter" => KeyCode::Enter,
        "backspace" => KeyCode::Backspace,
        "insert" => KeyCode::Insert,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        f if f.starts_with('f') && f.len() > 1 && f[1..].chars().all(|c| c.is_ascii_digit()) => {
            KeyCode::F(f[1..].parse()?)
        }
        c if c.chars().count() == 1 => KeyCode::Char(c.chars().next().unwrap()),
        _ => bail!(
            "unknown key `{s}`: use a letter, a digit, space, tab, insert, home, end, pageup, pagedown or f1-f24"
        ),
    })
}

/// Guard that puts the terminal back as it was.
struct RawMode {
    enhanced: bool,
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if self.enhanced {
            let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = terminal::disable_raw_mode();
    }
}

/// Read the terminal on a blocking thread and send PTT events.
/// Returns the mode chosen for this terminal.
pub fn spawn(key: KeyCode, tx: mpsc::UnboundedSender<Input>) -> Result<Mode> {
    terminal::enable_raw_mode()?;
    let enhanced = !cfg!(windows)
        && terminal::supports_keyboard_enhancement().unwrap_or(false)
        && execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::REPORT_EVENT_TYPES)
        )
        .is_ok();
    let mode = if cfg!(windows) || enhanced {
        Mode::Hold
    } else {
        Mode::Toggle
    };

    std::thread::spawn(move || {
        let _guard = RawMode { enhanced };
        let mut talking = false;
        loop {
            let Ok(ev) = event::read() else { break };
            let Event::Key(k) = ev else { continue };
            let ctrl_c =
                k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
            let quit =
                ctrl_c || (k.code != key && matches!(k.code, KeyCode::Char('q') | KeyCode::Esc));
            if quit && k.kind == KeyEventKind::Press {
                let _ = tx.send(Input::Quit);
                break;
            }
            if k.code != key {
                continue; // Unbound keys are dropped here and never stored.
            }
            let next = match (mode, k.kind) {
                (Mode::Hold, KeyEventKind::Press | KeyEventKind::Repeat) => true,
                (Mode::Hold, KeyEventKind::Release) => false,
                (Mode::Toggle, KeyEventKind::Press) => !talking,
                (Mode::Toggle, _) => talking,
            };
            if next != talking {
                talking = next;
                let _ = tx.send(if talking {
                    Input::TalkStart
                } else {
                    Input::TalkStop
                });
            }
        }
    });
    Ok(mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys() {
        assert_eq!(parse_key("space").unwrap(), KeyCode::Char(' '));
        assert_eq!(parse_key("F13").unwrap(), KeyCode::F(13));
        assert_eq!(parse_key("v").unwrap(), KeyCode::Char('v'));
        assert!(parse_key("hyperspace").is_err());
    }
}
