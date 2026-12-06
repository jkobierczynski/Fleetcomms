//! Client settings that are not secret: push-to-talk bindings and the overlay.
//! Stored as `client.toml` next to the session files.

use anyhow::{Context, Result};
use fleetcomms_input::Binding;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub ptt: Ptt,
    #[serde(default)]
    pub overlay: OverlaySettings,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OverlaySettings {
    /// Show the in-game roster while in a voice room.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// top-left, top-right, bottom-left or bottom-right.
    #[serde(default = "top_left")]
    pub corner: String,
    /// Keep the overlay out of screenshots, recordings and streams.
    #[serde(default)]
    pub hide_from_capture: bool,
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
        Ok(Some(fleetcomms_overlay::Options {
            corner: self
                .corner
                .parse()
                .context("bad overlay corner in client.toml")?,
            hide_from_capture: self.hide_from_capture,
        }))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ptt {
    /// Any of these held means talking, e.g. "hid:3344:0194:37" or "key:0x14".
    #[serde(default)]
    pub bindings: Vec<String>,
}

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

    /// The saved bindings, parsed; duplicates are dropped.
    pub fn bindings(&self) -> Result<Vec<Binding>> {
        let mut out: Vec<Binding> = Vec::new();
        for s in &self.ptt.bindings {
            let b: Binding = s
                .parse()
                .with_context(|| format!("bad push-to-talk binding in client.toml: `{s}`"))?;
            if !out.contains(&b) {
                out.push(b);
            }
        }
        Ok(out)
    }

    pub fn set_bindings(&mut self, bindings: &[Binding]) {
        self.ptt.bindings = bindings.iter().map(ToString::to_string).collect();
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
        c.set_bindings(&b);
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.bindings().unwrap(), b);
        let empty: Config = toml::from_str("").unwrap();
        assert!(empty.bindings().unwrap().is_empty());
        assert!(empty.overlay.options().unwrap().is_some());
        let off: Config = toml::from_str("[overlay]\nenabled = false").unwrap();
        assert!(off.overlay.options().unwrap().is_none());
        let br: Config =
            toml::from_str("[overlay]\ncorner = \"bottom-right\"\nhide_from_capture = true")
                .unwrap();
        let o = br.overlay.options().unwrap().unwrap();
        assert_eq!(o.corner, fleetcomms_overlay::Corner::BottomRight);
        assert!(o.hide_from_capture);
    }
}
