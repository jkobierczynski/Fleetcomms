//! Push-to-talk input that works while another window (the game) has focus.
//!
//! On Windows a hidden window registers for Raw Input with `RIDEV_INPUTSINK`
//! for keyboards, mice and HID game controllers (joysticks, throttles, pedals,
//! gamepads). HID buttons are read through the HID parser, so devices with
//! more than 32 buttons (VIRPIL, VKB) work.
//!
//! Privacy: the input thread compares each event with the bindings and drops
//! everything else on the spot. Nothing is logged or stored, and only edges of
//! bound buttons ever leave the thread. Capture mode (the binder) reports one
//! press and then stops.

use anyhow::{Context, Result, bail};
use std::fmt;
use std::str::FromStr;

mod level;
#[cfg(windows)]
mod windows;

pub use level::{FLOOR_DB, MicMeter, VoiceGate, level_db, mic_levels};

/// One physical button or key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Binding {
    /// A keyboard key by Windows virtual-key code. Left and right modifier
    /// keys are distinct (for example 0xA2 left Ctrl, 0xA3 right Ctrl).
    Key(u16),
    /// A mouse button: 3 middle, 4 and 5 the side buttons. (1 and 2, left and
    /// right, are not offered: binding them would transmit on every click.)
    Mouse(u8),
    /// A HID game controller button, identified by the device's USB vendor
    /// and product id and the button number (usage on the Button page).
    Hid { vid: u16, pid: u16, button: u16 },
}

impl fmt::Display for Binding {
    /// The stable text form stored in the config file.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Binding::Key(vk) => write!(f, "key:{vk:#04x}"),
            Binding::Mouse(b) => write!(f, "mouse:{b}"),
            Binding::Hid { vid, pid, button } => write!(f, "hid:{vid:04x}:{pid:04x}:{button}"),
        }
    }
}

fn hex16(s: &str) -> Result<u16> {
    let s = s.trim_start_matches("0x").trim_start_matches("0X");
    u16::from_str_radix(s, 16).with_context(|| format!("`{s}` is not a hex number"))
}

impl FromStr for Binding {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let parts: Vec<&str> = s.trim().split(':').collect();
        match parts.as_slice() {
            ["key", vk] => {
                let vk = hex16(vk)?;
                if vk == 0 || vk > 0xFE {
                    bail!("key code {vk:#x} is out of range");
                }
                Ok(Binding::Key(vk))
            }
            ["mouse", b] => match b.parse::<u8>() {
                Ok(b @ 3..=5) => Ok(Binding::Mouse(b)),
                _ => bail!("mouse button must be 3, 4 or 5"),
            },
            ["hid", vid, pid, button] => {
                let button: u16 = button.parse().context("HID button must be a number")?;
                if button == 0 {
                    bail!("HID buttons are numbered from 1");
                }
                Ok(Binding::Hid {
                    vid: hex16(vid)?,
                    pid: hex16(pid)?,
                    button,
                })
            }
            _ => bail!("unknown binding `{s}`: expected key:0x.., mouse:N or hid:VVVV:PPPP:N"),
        }
    }
}

impl Binding {
    /// A name for people, such as "Caps Lock" or "Joystick 3344:0194 button 37".
    pub fn describe(&self) -> String {
        match self {
            Binding::Key(vk) => key_name(*vk),
            Binding::Mouse(3) => "Middle mouse button".into(),
            Binding::Mouse(b) => format!("Mouse button {b}"),
            Binding::Hid { vid, pid, button } => {
                format!("Controller {vid:04x}:{pid:04x} button {button}")
            }
        }
    }
}

/// Names for keys whose Windows key name is unhelpful or missing.
fn key_name(vk: u16) -> String {
    let fixed = match vk {
        0xA0 => Some("Left Shift"),
        0xA1 => Some("Right Shift"),
        0xA2 => Some("Left Ctrl"),
        0xA3 => Some("Right Ctrl"),
        0xA4 => Some("Left Alt"),
        0xA5 => Some("Right Alt"),
        0x20 => Some("Space"),
        0x14 => Some("Caps Lock"),
        _ => None,
    };
    if let Some(n) = fixed {
        return n.into();
    }
    #[cfg(windows)]
    if let Some(n) = windows::key_name(vk) {
        return n;
    }
    match vk {
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        _ => format!("Key {vk:#04x}"),
    }
}

/// A press or release of one of the bindings passed to [`listen`], by index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    pub index: usize,
    pub pressed: bool,
}

/// What capture mode saw first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Captured {
    Pressed(Binding),
    /// Esc was pressed.
    Cancelled,
}

/// The running input thread. Dropping it stops the thread and waits for it.
pub struct Listener {
    #[cfg(windows)]
    _inner: windows::Thread,
}

/// Watch the given bindings in the background and call `on_edge` for each
/// press and release. Key repeat is filtered out: a held key gives one press.
pub fn listen(
    bindings: Vec<Binding>,
    on_edge: impl FnMut(Edge) + Send + 'static,
) -> Result<Listener> {
    #[cfg(windows)]
    {
        Ok(Listener {
            _inner: windows::Thread::start(windows::Mode::Listen {
                bindings,
                on_edge: Box::new(on_edge),
            })?,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (bindings, on_edge);
        bail!("background push-to-talk needs Windows")
    }
}

/// Wait for the next key, mouse button (middle, 4, 5) or controller button
/// to be pressed anywhere, and return it. Esc cancels.
pub fn capture(timeout: std::time::Duration) -> Result<Captured> {
    #[cfg(windows)]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = windows::Thread::start(windows::Mode::Capture {
            on_capture: Some(Box::new(move |c| {
                let _ = tx.send(c);
            })),
        })?;
        let got = rx.recv_timeout(timeout);
        drop(thread);
        got.context("nothing was pressed in time")
    }
    #[cfg(not(windows))]
    {
        let _ = timeout;
        bail!("the binder needs Windows")
    }
}

/// Combines edges from several bindings into one push-to-talk state: talking
/// while any bound button is held.
#[derive(Debug, Default)]
pub struct AnyHeld {
    held: Vec<bool>,
}

impl AnyHeld {
    pub fn new(count: usize) -> Self {
        Self {
            held: vec![false; count],
        }
    }

    /// Apply an edge; returns the new state if it changed.
    pub fn apply(&mut self, e: Edge) -> Option<bool> {
        let before = self.held.iter().any(|h| *h);
        if let Some(h) = self.held.get_mut(e.index) {
            *h = e.pressed;
        }
        let after = self.held.iter().any(|h| *h);
        (before != after).then_some(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_round_trip() {
        for s in ["key:0x14", "mouse:4", "hid:3344:0194:37"] {
            let b: Binding = s.parse().unwrap();
            assert_eq!(b.to_string(), s);
        }
        assert_eq!(
            "hid:3344:0194:37".parse::<Binding>().unwrap(),
            Binding::Hid {
                vid: 0x3344,
                pid: 0x0194,
                button: 37
            }
        );
        assert!("mouse:1".parse::<Binding>().is_err());
        assert!("hid:3344:0194:0".parse::<Binding>().is_err());
        assert!("key:0x00".parse::<Binding>().is_err());
        assert!("joystick:1".parse::<Binding>().is_err());
    }

    #[test]
    fn describes_bindings() {
        assert_eq!(Binding::Key(0xA3).describe(), "Right Ctrl");
        assert_eq!(Binding::Mouse(4).describe(), "Mouse button 4");
        assert_eq!(
            Binding::Hid {
                vid: 0x3344,
                pid: 0x0194,
                button: 37
            }
            .describe(),
            "Controller 3344:0194 button 37"
        );
    }

    #[test]
    fn any_held_combines_bindings() {
        let mut s = AnyHeld::new(2);
        assert_eq!(
            s.apply(Edge {
                index: 0,
                pressed: true
            }),
            Some(true)
        );
        assert_eq!(
            s.apply(Edge {
                index: 1,
                pressed: true
            }),
            None
        );
        assert_eq!(
            s.apply(Edge {
                index: 0,
                pressed: false
            }),
            None
        );
        assert_eq!(
            s.apply(Edge {
                index: 1,
                pressed: false
            }),
            Some(false)
        );
        assert_eq!(
            s.apply(Edge {
                index: 7,
                pressed: true
            }),
            None
        );
    }
}
