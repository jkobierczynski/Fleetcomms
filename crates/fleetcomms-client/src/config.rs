//! Client settings that are not secret: push-to-talk bindings, the overlay
//! and in-game chat (typing hotkey, canned messages, text-to-speech).
//! Stored as `client.toml` next to the session files.

use anyhow::{Context, Result};
use fleetcomms_input::Binding;
use fleetcomms_proto::Net;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub ptt: Ptt,
    #[serde(default)]
    pub overlay: OverlaySettings,
    #[serde(default)]
    pub chat: ChatSettings,
    #[serde(default)]
    pub voice: VoiceSettings,
    #[serde(default)]
    pub audio: AudioSettings,
}

/// Which microphone and headphones voice uses; unset means the Windows default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone: Option<AudioDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headphones: Option<AudioDevice>,
}

/// A device as the audio system reports it. The id finds it again after it is
/// unplugged and plugged back in; the name is shown, and used when the id is
/// gone (a new driver, another USB port).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

/// Voice activation: transmit on your group while you speak, where the
/// channel allows it, instead of holding push-to-talk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceSettings {
    #[serde(default)]
    pub activation: bool,
    /// Speech louder than this (dBFS, -96 silent to 0 loudest) opens the mic.
    #[serde(default = "default_threshold")]
    pub threshold_db: f32,
}

fn default_threshold() -> f32 {
    -45.0
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            activation: false,
            threshold_db: default_threshold(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChatSettings {
    /// Opens the overlay's text box while in voice, e.g. "shift+key:0x0d"
    /// (Shift+Enter, the default), "key:0x77" or a joystick button. Empty
    /// turns it off.
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    /// Read incoming chat aloud while in voice.
    #[serde(default)]
    pub speak: bool,
    /// -10 (slow) to 10 (fast).
    #[serde(default)]
    pub speak_rate: i32,
    /// 0 to 100.
    #[serde(default = "default_volume")]
    pub speak_volume: u16,
    /// Buttons that post a fixed message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub canned: Vec<Canned>,
    /// How long chat lines stay in the overlay, in seconds.
    #[serde(default = "default_overlay_secs")]
    pub overlay_secs: u32,
}

fn default_overlay_secs() -> u32 {
    10
}

/// The overlay keeps chat lines between these many seconds.
pub const OVERLAY_SECS: std::ops::RangeInclusive<u32> = 3..=120;

pub fn default_hotkey() -> String {
    "shift+key:0x0d".into()
}

fn default_volume() -> u16 {
    80
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            hotkey: default_hotkey(),
            speak: false,
            speak_rate: 0,
            speak_volume: default_volume(),
            canned: Vec::new(),
            overlay_secs: default_overlay_secs(),
        }
    }
}

/// A button that posts a fixed message, e.g. "RTB" to the group chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Canned {
    pub binding: String,
    pub text: String,
    /// group, command, channel or org.
    #[serde(default = "default_to")]
    pub to: CannedTo,
}

fn default_to() -> CannedTo {
    CannedTo::Group
}

/// Which chat a canned message goes to, relative to the channel you are in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CannedTo {
    /// Your group's chat.
    Group,
    /// The channel's command chat (group leads and Fleet command).
    Command,
    /// The whole channel's chat.
    Channel,
    /// The org chat.
    Org,
}

impl CannedTo {
    pub fn tag(self) -> &'static str {
        match self {
            CannedTo::Group => "group",
            CannedTo::Command => "command",
            CannedTo::Channel => "channel",
            CannedTo::Org => "org",
        }
    }
}

impl ChatSettings {
    /// The typing hotkey, or `None` when it is off.
    pub fn hotkey(&self) -> Result<Option<crate::hotkey::Hotkey>> {
        let h = self.hotkey.trim();
        if h.is_empty() || h.eq_ignore_ascii_case("off") {
            return Ok(None);
        }
        Ok(Some(h.parse().with_context(|| {
            format!("bad chat hotkey in client.toml: `{h}`")
        })?))
    }

    /// The canned messages with their parsed bindings.
    pub fn canned(&self) -> Result<Vec<(Binding, Canned)>> {
        self.canned
            .iter()
            .map(|c| {
                let b: Binding = c.binding.parse().with_context(|| {
                    format!("bad canned message binding in client.toml: `{}`", c.binding)
                })?;
                Ok((b, c.clone()))
            })
            .collect()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OverlaySettings {
    /// Show the in-game roster while in a voice room.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// top-left, top-right, bottom-left or bottom-right.
    #[serde(default = "top_left")]
    pub corner: String,
    /// Exact top-left position in screen pixels; overrides `corner` when
    /// both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    /// 1.0 is solid, 0.2 is the most see-through.
    #[serde(default = "solid")]
    pub opacity: f32,
    /// Keep the overlay out of screenshots, recordings and streams.
    #[serde(default)]
    pub hide_from_capture: bool,
}

fn solid() -> f32 {
    1.0
}

fn yes() -> bool {
    true
}

fn top_left() -> String {
    "top-left".into()
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            corner: top_left(),
            x: None,
            y: None,
            opacity: solid(),
            hide_from_capture: false,
        }
    }
}

impl OverlaySettings {
    /// The overlay options, or `None` when it is switched off.
    pub fn options(&self) -> Result<Option<fleetcomms_overlay::Options>> {
        if !self.enabled {
            return Ok(None);
        }
        Ok(Some(self.validated()?))
    }

    /// The settings as overlay options, whether or not it is enabled.
    pub fn validated(&self) -> Result<fleetcomms_overlay::Options> {
        if !(fleetcomms_overlay::MIN_OPACITY..=1.0).contains(&self.opacity) {
            anyhow::bail!(
                "overlay opacity must be between {} and 1.0",
                fleetcomms_overlay::MIN_OPACITY
            );
        }
        let at = match (self.x, self.y) {
            (Some(x), Some(y)) => Some((x, y)),
            (None, None) => None,
            _ => anyhow::bail!("set both overlay x and y, or neither"),
        };
        Ok(fleetcomms_overlay::Options {
            corner: self
                .corner
                .parse()
                .context("bad overlay corner in client.toml")?,
            at,
            opacity: self.opacity,
            hide_from_capture: self.hide_from_capture,
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ptt {
    /// PTT 1, own group. Any of these held means talking, e.g.
    /// "hid:3344:0194:37" or "key:0x14".
    #[serde(default)]
    pub bindings: Vec<String>,
    /// PTT 2, the command net (group leads and Fleet command).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// PTT 3, broadcast to every group in the channel (Fleet command).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub broadcast: Vec<String>,
}

impl Ptt {
    fn list(&self, net: Net) -> &Vec<String> {
        match net {
            Net::Command => &self.command,
            Net::Broadcast => &self.broadcast,
            Net::Primary | Net::Monitor => &self.bindings,
        }
    }

    fn list_mut(&mut self, net: Net) -> &mut Vec<String> {
        match net {
            Net::Command => &mut self.command,
            Net::Broadcast => &mut self.broadcast,
            Net::Primary | Net::Monitor => &mut self.bindings,
        }
    }
}

/// The nets that have their own push-to-talk.
pub const PTT_NETS: [Net; 3] = [Net::Primary, Net::Command, Net::Broadcast];

impl Config {
    fn path() -> Result<std::path::PathBuf> {
        Ok(crate::store::dir()?.join("client.toml"))
    }

    pub fn load() -> Result<Config> {
        let path = Self::path()?;
        match std::fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("reading {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, toml::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Every saved binding with the net it talks on.
    pub fn all_bindings(&self) -> Result<Vec<(Net, Binding)>> {
        let mut out = Vec::new();
        for net in PTT_NETS {
            for b in self.bindings_for(net)? {
                out.push((net, b));
            }
        }
        Ok(out)
    }

    /// The saved bindings for one net, parsed; duplicates are dropped.
    pub fn bindings_for(&self, net: Net) -> Result<Vec<Binding>> {
        let mut out: Vec<Binding> = Vec::new();
        for s in self.ptt.list(net) {
            let b: Binding = s
                .parse()
                .with_context(|| format!("bad push-to-talk binding in client.toml: `{s}`"))?;
            if !out.contains(&b) {
                out.push(b);
            }
        }
        Ok(out)
    }

    pub fn set_bindings_for(&mut self, net: Net, bindings: &[Binding]) {
        *self.ptt.list_mut(net) = bindings.iter().map(ToString::to_string).collect();
    }

    /// Free a button for a new use: take it off every push-to-talk net
    /// (except `keep`) and canned message. Returns what it did, for people.
    pub fn release(&mut self, b: Binding, keep: Option<Net>) -> Result<Vec<String>> {
        let mut said = Vec::new();
        for net in PTT_NETS.into_iter().filter(|n| Some(*n) != keep) {
            let mut theirs = self.bindings_for(net)?;
            if theirs.contains(&b) {
                theirs.retain(|x| *x != b);
                self.set_bindings_for(net, &theirs);
                said.push(format!(
                    "{} no longer talks on the {net} net.",
                    b.describe()
                ));
            }
        }
        let before = self.chat.canned.len();
        let mut dropped = Vec::new();
        self.chat.canned.retain(|c| {
            let same = c.binding.parse::<Binding>().is_ok_and(|x| x == b);
            if same {
                dropped.push(c.text.clone());
            }
            !same
        });
        if self.chat.canned.len() != before {
            for t in dropped {
                said.push(format!("{} no longer sends \"{t}\".", b.describe()));
            }
        }
        Ok(said)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_bindings() {
        let mut c = Config::default();
        let b = vec![
            Binding::Key(0x14),
            Binding::Hid {
                vid: 0x3344,
                pid: 0x0194,
                button: 37,
            },
        ];
        c.set_bindings_for(Net::Primary, &b);
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.bindings_for(Net::Primary).unwrap(), b);
        c.set_bindings_for(Net::Command, &[Binding::Mouse(4)]);
        let back: Config = toml::from_str(&toml::to_string_pretty(&c).unwrap()).unwrap();
        assert_eq!(
            back.all_bindings().unwrap(),
            vec![
                (Net::Primary, b[0]),
                (Net::Primary, b[1]),
                (Net::Command, Binding::Mouse(4))
            ]
        );
        let empty: Config = toml::from_str("").unwrap();
        assert!(empty.all_bindings().unwrap().is_empty());
        assert!(empty.overlay.options().unwrap().is_some());
        let off: Config = toml::from_str("[overlay]\nenabled = false").unwrap();
        assert!(off.overlay.options().unwrap().is_none());
        let br: Config =
            toml::from_str("[overlay]\ncorner = \"bottom-right\"\nhide_from_capture = true")
                .unwrap();
        let o = br.overlay.options().unwrap().unwrap();
        assert_eq!(o.corner, fleetcomms_overlay::Corner::BottomRight);
        assert!(o.hide_from_capture);
        assert_eq!(o.opacity, 1.0);
        assert_eq!(o.at, None);
        let placed: Config = toml::from_str("[overlay]\nx = 1500\ny = 300\nopacity = 0.6").unwrap();
        let o = placed.overlay.options().unwrap().unwrap();
        assert_eq!(o.at, Some((1500, 300)));
        assert_eq!(o.opacity, 0.6);
        let half: Config = toml::from_str("[overlay]\nx = 10").unwrap();
        assert!(half.overlay.options().is_err());
        let faint: Config = toml::from_str("[overlay]\nopacity = 0.05").unwrap();
        assert!(faint.overlay.options().is_err());
    }

    #[test]
    fn chat_settings() {
        let empty: Config = toml::from_str("").unwrap();
        let h = empty.chat.hotkey().unwrap().unwrap();
        assert_eq!(h.to_string(), "shift+key:0x0d");
        assert!(!empty.chat.speak);
        let off: Config = toml::from_str("[chat]\nhotkey = \"off\"").unwrap();
        assert!(off.chat.hotkey().unwrap().is_none());
        let mut c: Config = toml::from_str(
            "[chat]\nspeak = true\n[[chat.canned]]\nbinding = \"hid:3344:0194:12\"\ntext = \"RTB\"\n\
             [[chat.canned]]\nbinding = \"key:0x77\"\ntext = \"Need medical\"\nto = \"channel\"",
        )
        .unwrap();
        let canned = c.chat.canned().unwrap();
        assert_eq!(canned.len(), 2);
        assert_eq!(canned[0].1.to, CannedTo::Group);
        assert_eq!(canned[1].1.to, CannedTo::Channel);
        c.set_bindings_for(Net::Command, &[Binding::Key(0x77)]);
        let said = c.release(Binding::Key(0x77), None).unwrap();
        assert_eq!(said.len(), 2);
        assert!(c.bindings_for(Net::Command).unwrap().is_empty());
        assert_eq!(c.chat.canned.len(), 1);
        let back: Config = toml::from_str(&toml::to_string_pretty(&c).unwrap()).unwrap();
        assert_eq!(back.chat.canned, c.chat.canned);
        assert!(back.chat.speak);
    }
}
