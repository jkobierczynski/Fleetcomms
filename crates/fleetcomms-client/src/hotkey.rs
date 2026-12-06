//! The chat typing hotkey: a key or button, optionally with Shift, Ctrl or
//! Alt held. Stored as "shift+key:0x0d"; typed as "shift+enter", "ctrl+t",
//! "f9" or a binding such as "hid:3344:0194:12".

use anyhow::{Result, bail};
use fleetcomms_input::Binding;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    Shift,
    Ctrl,
    Alt,
}

impl Modifier {
    /// The left and right keys of this modifier.
    pub fn keys(self) -> [Binding; 2] {
        match self {
            Modifier::Shift => [Binding::Key(0xA0), Binding::Key(0xA1)],
            Modifier::Ctrl => [Binding::Key(0xA2), Binding::Key(0xA3)],
            Modifier::Alt => [Binding::Key(0xA4), Binding::Key(0xA5)],
        }
    }

    fn name(self) -> &'static str {
        match self {
            Modifier::Shift => "shift",
            Modifier::Ctrl => "ctrl",
            Modifier::Alt => "alt",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub modifier: Option<Modifier>,
    pub key: Binding,
}

impl fmt::Display for Hotkey {
    /// The form stored in client.toml.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.modifier {
            Some(m) => write!(f, "{}+{}", m.name(), self.key),
            None => write!(f, "{}", self.key),
        }
    }
}

/// A key by name: letters, digits, f1-f24 and a few named keys.
fn key_by_name(s: &str) -> Option<u16> {
    let s = s.to_ascii_lowercase();
    let named = match s.as_str() {
        "enter" | "return" => Some(0x0D),
        "space" => Some(0x20),
        "tab" => Some(0x09),
        "backspace" => Some(0x08),
        "insert" => Some(0x2D),
        "delete" => Some(0x2E),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" => Some(0x21),
        "pagedown" => Some(0x22),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    let mut chars = s.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && c.is_ascii_alphanumeric()
    {
        return Some(c.to_ascii_uppercase() as u16);
    }
    if let Some(n) = s.strip_prefix('f')
        && let Ok(n) = n.parse::<u16>()
        && (1..=24).contains(&n)
    {
        return Some(0x6F + n);
    }
    None
}

impl FromStr for Hotkey {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        let (modifier, rest) = match s.split_once('+') {
            Some((m, rest)) => {
                let m = match m.trim().to_ascii_lowercase().as_str() {
                    "shift" => Modifier::Shift,
                    "ctrl" | "control" => Modifier::Ctrl,
                    "alt" => Modifier::Alt,
                    other => bail!("unknown modifier `{other}`: use shift, ctrl or alt"),
                };
                (Some(m), rest.trim())
            }
            None => (None, s),
        };
        let key = if rest.contains(':') {
            rest.parse::<Binding>()?
        } else {
            match key_by_name(rest) {
                Some(vk) => Binding::Key(vk),
                None => bail!(
                    "unknown key `{rest}`: use a letter, digit, f1-f24, enter, space, tab, insert, \
                     delete, home, end, pageup, pagedown or a binding like key:0x0d"
                ),
            }
        };
        if let (Some(m), Binding::Key(_)) = (modifier, key)
            && m.keys().contains(&key)
        {
            bail!("a modifier on its own cannot be the hotkey");
        }
        if modifier.is_some() && !matches!(key, Binding::Key(_)) {
            bail!("shift, ctrl and alt only combine with keyboard keys");
        }
        Ok(Hotkey { modifier, key })
    }
}

impl Hotkey {
    /// For people, e.g. "Shift+Enter".
    pub fn describe(&self) -> String {
        let key = match self.key {
            Binding::Key(0x0D) => "Enter".to_string(),
            k => k.describe(),
        };
        match self.modifier {
            Some(Modifier::Shift) => format!("Shift+{key}"),
            Some(Modifier::Ctrl) => format!("Ctrl+{key}"),
            Some(Modifier::Alt) => format!("Alt+{key}"),
            None => key,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hotkeys() {
        let h: Hotkey = "shift+enter".parse().unwrap();
        assert_eq!(h.to_string(), "shift+key:0x0d");
        assert_eq!(h.describe(), "Shift+Enter");
        assert_eq!("shift+key:0x0d".parse::<Hotkey>().unwrap(), h);
        assert_eq!(
            "Ctrl+T".parse::<Hotkey>().unwrap(),
            Hotkey {
                modifier: Some(Modifier::Ctrl),
                key: Binding::Key(0x54)
            }
        );
        assert_eq!(
            "f9".parse::<Hotkey>().unwrap().key,
            Binding::Key(0x78),
            "F9 is VK 0x78"
        );
        let hid: Hotkey = "hid:3344:0194:12".parse().unwrap();
        assert_eq!(hid.modifier, None);
        assert_eq!(hid.to_string(), "hid:3344:0194:12");
        assert!("shift+hid:3344:0194:12".parse::<Hotkey>().is_err());
        assert!("shift+key:0xa0".parse::<Hotkey>().is_err());
        assert!("hyper+t".parse::<Hotkey>().is_err());
        assert!("warp".parse::<Hotkey>().is_err());
    }
}
