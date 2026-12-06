//! Push-to-talk input.
//!
//! Two sources:
//! - [`spawn_global`]: the bindings saved with `fleetcomms bind`, read through
//!   Windows Raw Input and HID, so they work while Star Citizen has focus.
//! - [`spawn`]: the terminal. It always handles leaving (q, Esc, Ctrl+C) and,
//!   when no global bindings are used, a terminal PTT key that only works
//!   while the terminal has focus.
//!
//! Windows consoles report key releases, so terminal PTT is hold-to-talk
//! there. Other terminals usually only report presses; then the key toggles.

use anyhow::{Result, bail};
use crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{execute, terminal};
use fleetcomms_proto::Net;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    TalkStart(Net),
    TalkStop(Net),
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

/// Puts the terminal back as it was.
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

/// The running PTT reader. Dropping it stops the reader thread, waits for it,
/// and only then restores the terminal.
pub struct Reader {
    pub mode: Mode,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    _raw: RawMode,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Shift turns 'v' into 'V'; the binding should not care.
fn normalize(code: KeyCode) -> KeyCode {
    match code {
        KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
        other => other,
    }
}

/// Read the terminal on a background thread and send PTT events for `key`
/// (if any) and a quit event for q, Esc or Ctrl+C.
pub fn spawn(key: Option<KeyCode>, tx: mpsc::UnboundedSender<Input>) -> Result<Reader> {
    let key = key.map(normalize);
    terminal::enable_raw_mode()?;
    let enhanced = !cfg!(windows)
        && terminal::supports_keyboard_enhancement().unwrap_or(false)
        && execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::REPORT_EVENT_TYPES)
        )
        .is_ok();
    let raw = RawMode { enhanced };
    let mode = if cfg!(windows) || enhanced {
        Mode::Hold
    } else {
        Mode::Toggle
    };
    let stop = Arc::new(AtomicBool::new(false));

    let stop_flag = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut talking = false;
        while !stop_flag.load(Ordering::Relaxed) {
            // Poll so the thread notices `stop` instead of blocking forever.
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => break,
            }
            let Ok(Event::Key(k)) = event::read() else {
                continue;
            };
            let code = normalize(k.code);
            let ctrl_c = code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
            let quit =
                ctrl_c || (Some(code) != key && matches!(code, KeyCode::Char('q') | KeyCode::Esc));
            if quit && k.kind == KeyEventKind::Press {
                let _ = tx.send(Input::Quit);
                break;
            }
            if Some(code) != key {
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
                    Input::TalkStart(Net::Primary)
                } else {
                    Input::TalkStop(Net::Primary)
                });
            }
        }
    });
    Ok(Reader {
        mode,
        stop,
        thread: Some(thread),
        _raw: raw,
    })
}

/// Background push-to-talk from the saved bindings: talking on a net while
/// any of its bindings is held, whichever window has focus.
pub fn spawn_global(
    bindings: Vec<(Net, fleetcomms_input::Binding)>,
    tx: mpsc::UnboundedSender<Input>,
) -> Result<fleetcomms_input::Listener> {
    let mut nets = PerNet::new(bindings.iter().map(|(n, _)| *n).collect());
    fleetcomms_input::listen(
        bindings.into_iter().map(|(_, b)| b).collect(),
        move |edge| {
            if let Some(input) = nets.apply(edge) {
                let _ = tx.send(input);
            }
        },
    )
}

/// Tracks which bindings are held, per net.
struct PerNet {
    /// The net of each binding, by index.
    nets: Vec<Net>,
    held: Vec<bool>,
}

impl PerNet {
    fn new(nets: Vec<Net>) -> Self {
        let held = vec![false; nets.len()];
        Self { nets, held }
    }

    fn talking(&self, net: Net) -> bool {
        self.nets
            .iter()
            .zip(&self.held)
            .any(|(n, h)| *n == net && *h)
    }

    fn apply(&mut self, e: fleetcomms_input::Edge) -> Option<Input> {
        let net = *self.nets.get(e.index)?;
        let before = self.talking(net);
        self.held[e.index] = e.pressed;
        let after = self.talking(net);
        (before != after).then_some(if after {
            Input::TalkStart(net)
        } else {
            Input::TalkStop(net)
        })
    }
}

/// The key that leaves the room, given the terminal PTT key.
pub fn leave_key(ptt: Option<KeyCode>) -> &'static str {
    if ptt.map(normalize) == Some(KeyCode::Char('q')) {
        "Esc"
    } else {
        "q"
    }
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
        assert_eq!(normalize(KeyCode::Char('V')), KeyCode::Char('v'));
        assert_eq!(leave_key(Some(KeyCode::Char('q'))), "Esc");
        assert_eq!(leave_key(Some(KeyCode::Char(' '))), "q");
        assert_eq!(leave_key(None), "q");
    }

    #[test]
    fn nets_have_separate_buttons() {
        use fleetcomms_input::Edge;
        let mut p = PerNet::new(vec![Net::Primary, Net::Primary, Net::Command]);
        let e = |index, pressed| Edge { index, pressed };
        assert_eq!(p.apply(e(0, true)), Some(Input::TalkStart(Net::Primary)));
        assert_eq!(p.apply(e(1, true)), None);
        assert_eq!(p.apply(e(2, true)), Some(Input::TalkStart(Net::Command)));
        assert_eq!(p.apply(e(0, false)), None);
        assert_eq!(p.apply(e(1, false)), Some(Input::TalkStop(Net::Primary)));
        assert_eq!(p.apply(e(2, false)), Some(Input::TalkStop(Net::Command)));
        assert_eq!(p.apply(e(9, true)), None);
    }
}
