//! Push-to-talk and chat input.
//!
//! Two sources:
//! - [`spawn_global`]: the bindings saved with `fleetcomms bind`, the chat
//!   typing hotkey and canned-message buttons, read through Windows Raw Input
//!   and HID, so they work while Star Citizen has focus.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    TalkStart(Net),
    TalkStop(Net),
    Quit,
    /// The chat hotkey was pressed: open the overlay's text box.
    TypeChat,
    /// A canned-message button was pressed, by index in the config.
    Canned(usize),
    /// The overlay's text box closed.
    Typed(fleetcomms_overlay::TypingDone),
    /// Voice activation heard speech (true) or silence (false).
    Vad(bool),
    /// "a" in the terminal: away / back.
    ToggleAway,
    /// The window asks to move to this group.
    MoveTo(String),
    /// The window sets the groups to monitor.
    Monitor(Vec<String>),
    /// The saved microphone or headphones changed: switch to them.
    AudioDevices,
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
                if code == KeyCode::Char('a') && k.kind == KeyEventKind::Press {
                    let _ = tx.send(Input::ToggleAway);
                }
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

/// What the global listener watches.
#[derive(Debug, Default)]
pub struct Actions {
    pub talk: Vec<(Net, fleetcomms_input::Binding)>,
    pub hotkey: Option<crate::hotkey::Hotkey>,
    /// Canned-message buttons, by index in the config.
    pub canned: Vec<fleetcomms_input::Binding>,
}

impl Actions {
    pub fn is_empty(&self) -> bool {
        self.talk.is_empty() && self.hotkey.is_none() && self.canned.is_empty()
    }
}

/// Background input from the saved bindings: talking on a net while any of
/// its bindings is held, the chat hotkey and canned-message buttons,
/// whichever window has focus.
pub fn spawn_global(
    actions: Actions,
    tx: mpsc::UnboundedSender<Input>,
) -> Result<fleetcomms_input::Listener> {
    let (mut router, bindings) = Router::new(actions);
    fleetcomms_input::listen(bindings, move |edge| {
        if let Some(input) = router.apply(edge) {
            let _ = tx.send(input);
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Talk(Net),
    /// Shift, Ctrl or Alt of the hotkey: only watched, never acted on.
    Modifier,
    Hotkey,
    Canned(usize),
}

/// Turns edges of the watched bindings into inputs.
struct Router {
    /// The role of each binding, by index.
    roles: Vec<Role>,
    held: Vec<bool>,
    needs_modifier: bool,
}

impl Router {
    fn new(a: Actions) -> (Self, Vec<fleetcomms_input::Binding>) {
        let mut roles = Vec::new();
        let mut bindings = Vec::new();
        for (net, b) in a.talk {
            roles.push(Role::Talk(net));
            bindings.push(b);
        }
        let mut needs_modifier = false;
        if let Some(h) = a.hotkey {
            if let Some(m) = h.modifier {
                needs_modifier = true;
                for k in m.keys() {
                    roles.push(Role::Modifier);
                    bindings.push(k);
                }
            }
            roles.push(Role::Hotkey);
            bindings.push(h.key);
        }
        for (i, b) in a.canned.into_iter().enumerate() {
            roles.push(Role::Canned(i));
            bindings.push(b);
        }
        let held = vec![false; roles.len()];
        (
            Self {
                roles,
                held,
                needs_modifier,
            },
            bindings,
        )
    }

    fn talking(&self, net: Net) -> bool {
        self.roles
            .iter()
            .zip(&self.held)
            .any(|(r, h)| *r == Role::Talk(net) && *h)
    }

    fn modifier_held(&self) -> bool {
        self.roles
            .iter()
            .zip(&self.held)
            .any(|(r, h)| *r == Role::Modifier && *h)
    }

    fn apply(&mut self, e: fleetcomms_input::Edge) -> Option<Input> {
        let role = *self.roles.get(e.index)?;
        let was = self.held[e.index];
        match role {
            Role::Talk(net) => {
                let before = self.talking(net);
                self.held[e.index] = e.pressed;
                let after = self.talking(net);
                (before != after).then_some(if after {
                    Input::TalkStart(net)
                } else {
                    Input::TalkStop(net)
                })
            }
            Role::Modifier => {
                self.held[e.index] = e.pressed;
                None
            }
            Role::Hotkey => {
                self.held[e.index] = e.pressed;
                (e.pressed && !was && (!self.needs_modifier || self.modifier_held()))
                    .then_some(Input::TypeChat)
            }
            Role::Canned(i) => {
                self.held[e.index] = e.pressed;
                (e.pressed && !was).then_some(Input::Canned(i))
            }
        }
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
        use fleetcomms_input::{Binding, Edge};
        let (mut p, bindings) = Router::new(Actions {
            talk: vec![
                (Net::Primary, Binding::Key(0x14)),
                (Net::Primary, Binding::Mouse(4)),
                (Net::Command, Binding::Mouse(5)),
            ],
            ..Default::default()
        });
        assert_eq!(bindings.len(), 3);
        let e = |index, pressed| Edge { index, pressed };
        assert_eq!(p.apply(e(0, true)), Some(Input::TalkStart(Net::Primary)));
        assert_eq!(p.apply(e(1, true)), None);
        assert_eq!(p.apply(e(2, true)), Some(Input::TalkStart(Net::Command)));
        assert_eq!(p.apply(e(0, false)), None);
        assert_eq!(p.apply(e(1, false)), Some(Input::TalkStop(Net::Primary)));
        assert_eq!(p.apply(e(2, false)), Some(Input::TalkStop(Net::Command)));
        assert_eq!(p.apply(e(9, true)), None);
    }

    #[test]
    fn hotkey_needs_its_modifier_and_canned_fire_once() {
        use fleetcomms_input::{Binding, Edge};
        let (mut p, bindings) = Router::new(Actions {
            talk: vec![(Net::Primary, Binding::Key(0xA3))],
            hotkey: Some("shift+enter".parse().unwrap()),
            canned: vec![Binding::Hid {
                vid: 1,
                pid: 2,
                button: 3,
            }],
        });
        // PTT, left and right Shift, Enter, the canned button.
        assert_eq!(bindings.len(), 5);
        assert_eq!(bindings[3], Binding::Key(0x0D));
        let e = |index, pressed| Edge { index, pressed };
        assert_eq!(p.apply(e(3, true)), None, "Enter alone");
        assert_eq!(p.apply(e(3, false)), None);
        assert_eq!(p.apply(e(2, true)), None, "right Shift");
        assert_eq!(p.apply(e(3, true)), Some(Input::TypeChat));
        assert_eq!(p.apply(e(3, true)), None, "repeat");
        assert_eq!(p.apply(e(3, false)), None);
        assert_eq!(p.apply(e(2, false)), None);
        assert_eq!(p.apply(e(3, true)), None, "Shift released");
        assert_eq!(p.apply(e(4, true)), Some(Input::Canned(0)));
        assert_eq!(p.apply(e(4, true)), None);
        assert_eq!(p.apply(e(4, false)), None);
        assert_eq!(p.apply(e(0, true)), Some(Input::TalkStart(Net::Primary)));
    }
}
