//! In-game overlay: a small roster in a screen corner showing who is in the
//! voice room and who is talking.
//!
//! On Windows it is a layered, click-through, always-on-top tool window that
//! never takes focus (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST |
//! WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`). It is drawn with Direct2D and
//! DirectWrite into a per-pixel-alpha bitmap and handed to the compositor with
//! `UpdateLayeredWindow`. It sits beside the game and never touches the game
//! process. The game must run in borderless windowed mode: no window can be
//! drawn over exclusive fullscreen.
//!
//! For typing a chat message the overlay briefly becomes a normal window:
//! [`Overlay::type_chat`] drops `WS_EX_TRANSPARENT`, takes focus and shows a
//! text box. Enter sends, Esc cancels; either way focus goes back to the game
//! and the overlay is click-through again. [`Speaker`] reads chat aloud with
//! the Windows speech voices (SAPI).

use anyhow::{Result, bail};
use std::str::FromStr;

#[cfg(windows)]
mod speech;
#[cfg(windows)]
mod windows;

/// Screen corner the overlay sits in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Corner {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl FromStr for Corner {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(
            match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
                "top-left" => Corner::TopLeft,
                "top-right" => Corner::TopRight,
                "bottom-left" => Corner::BottomLeft,
                "bottom-right" => Corner::BottomRight,
                _ => bail!(
                    "unknown corner `{s}`: use top-left, top-right, bottom-left or bottom-right"
                ),
            },
        )
    }
}

impl std::fmt::Display for Corner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Corner::TopLeft => "top-left",
            Corner::TopRight => "top-right",
            Corner::BottomLeft => "bottom-left",
            Corner::BottomRight => "bottom-right",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    pub corner: Corner,
    /// Exact top-left position in screen pixels (the main screen's top-left
    /// is 0,0). Overrides `corner` when set.
    pub at: Option<(i32, i32)>,
    /// 1.0 is solid; lower values let the game show through. Kept between
    /// [`MIN_OPACITY`] and 1.0 so the overlay never disappears by accident.
    pub opacity: f32,
    /// Keep the overlay out of screenshots, recordings and streams
    /// (`WDA_EXCLUDEFROMCAPTURE`, Windows 10 2004 and later).
    pub hide_from_capture: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            corner: Corner::TopLeft,
            at: None,
            opacity: 1.0,
            hide_from_capture: false,
        }
    }
}

pub const MIN_OPACITY: f32 = 0.2;

/// The window-wide alpha (0-255) for an opacity setting.
pub fn alpha(opacity: f32) -> u8 {
    let o = if opacity.is_finite() { opacity } else { 1.0 };
    (o.clamp(MIN_OPACITY, 1.0) * 255.0).round() as u8
}

impl Options {
    /// Where a `w`×`h` overlay goes, given the main screen's work area.
    pub fn place(&self, work: (i32, i32, i32, i32), w: i32, h: i32, scale: f32) -> (i32, i32) {
        self.at
            .unwrap_or_else(|| position(self.corner, work, w, h, scale))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub speaking: bool,
    pub is_me: bool,
    /// Set themselves away: drawn dimmed with "away".
    pub away: bool,
}

/// A recent chat message under the roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatLine {
    /// Short room tag, e.g. "GRP", "CMD", "ALL", "DM".
    pub tag: String,
    pub from: String,
    pub text: String,
}

/// What the overlay shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct View {
    /// Usually "Channel/Group".
    pub title: String,
    pub rows: Vec<Row>,
    /// The last few chat messages, newest last. The caller drops them after
    /// a few seconds so they fade from the game.
    pub chat: Vec<ChatLine>,
}

/// The most chat lines drawn (the newest).
pub const MAX_CHAT_LINES: usize = 4;

/// The newest chat lines that are drawn, each as one short line of text.
pub fn chat_lines(view: &View) -> Vec<String> {
    let skip = view.chat.len().saturating_sub(MAX_CHAT_LINES);
    view.chat[skip..]
        .iter()
        .map(|l| {
            let line = format!(
                "{} {}: {}",
                l.tag,
                l.from,
                l.text.replace(['\n', '\r'], " ")
            );
            shorten(&line, 44)
        })
        .collect()
}

fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max - 1).collect();
        format!("{cut}…")
    }
}

/// The longest message the overlay text box takes (the server allows more;
/// longer texts belong in the terminal or the panel).
pub const MAX_TYPED: usize = 400;

/// Where a typed message can go: one entry per chat, e.g. "GRP Wing Alpha".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub targets: Vec<String>,
    /// The target selected when the box opens.
    pub selected: usize,
}

/// A message typed in the overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Typed {
    /// Index into [`Prompt::targets`].
    pub target: usize,
    pub text: String,
}

/// A key in the text box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypingKey {
    Char(char),
    Backspace,
    /// Next chat; with Shift the previous one.
    Tab {
        back: bool,
    },
    Enter,
    Escape,
}

/// How a typing session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypingDone {
    Send(Typed),
    Cancel,
}

/// The text box's state while typing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Typing {
    pub prompt: Prompt,
    pub text: String,
}

impl Typing {
    pub fn new(mut prompt: Prompt) -> Self {
        if prompt.selected >= prompt.targets.len() {
            prompt.selected = 0;
        }
        Self {
            prompt,
            text: String::new(),
        }
    }

    /// Apply a key; returns how typing ended, if it did.
    pub fn key(&mut self, k: TypingKey) -> Option<TypingDone> {
        match k {
            TypingKey::Char(c) => {
                if !c.is_control() && self.text.chars().count() < MAX_TYPED {
                    self.text.push(c);
                }
                None
            }
            TypingKey::Backspace => {
                self.text.pop();
                None
            }
            TypingKey::Tab { back } => {
                let n = self.prompt.targets.len();
                if n > 0 {
                    self.prompt.selected = if back {
                        (self.prompt.selected + n - 1) % n
                    } else {
                        (self.prompt.selected + 1) % n
                    };
                }
                None
            }
            TypingKey::Escape => Some(TypingDone::Cancel),
            TypingKey::Enter => {
                let text = self.text.trim();
                if text.is_empty() || self.prompt.targets.is_empty() {
                    Some(TypingDone::Cancel)
                } else {
                    Some(TypingDone::Send(Typed {
                        target: self.prompt.selected,
                        text: text.to_string(),
                    }))
                }
            }
        }
    }

    /// The text box line: "To GRP Wing Alpha: hello_" with the start cut off
    /// when the text is long, so the caret end stays visible.
    pub fn line(&self) -> String {
        let to = self
            .prompt
            .targets
            .get(self.prompt.selected)
            .map(String::as_str)
            .unwrap_or("nowhere");
        let head = format!("{}: ", shorten(to, 18));
        let room = 44usize.saturating_sub(head.chars().count() + 1);
        let n = self.text.chars().count();
        let tail: String = if n > room {
            let t: String = self.text.chars().skip(n - room + 1).collect();
            format!("…{t}")
        } else {
            self.text.clone()
        };
        format!("{head}{tail}_")
    }

    /// The help line under the text box.
    pub fn hint(&self) -> &'static str {
        if self.prompt.targets.len() > 1 {
            "Enter send · Esc cancel · Tab other chat"
        } else {
            "Enter send · Esc cancel"
        }
    }
}

/// The most rows drawn; the rest are summarised as "+N more".
pub const MAX_ROWS: usize = 14;

/// Sizes in pixels at 100% scaling (96 DPI).
pub(crate) mod metrics {
    pub const WIDTH: f32 = 240.0;
    pub const PAD: f32 = 8.0;
    pub const HEADER: f32 = 24.0;
    pub const ROW: f32 = 24.0;
    pub const MARGIN: f32 = 16.0;
    /// Space between the roster and the chat lines.
    pub const GAP: f32 = 6.0;
    pub const CHAT_ROW: f32 = 18.0;
    /// The text box while typing.
    pub const TYPE_ROW: f32 = 24.0;
}

/// Lines to draw: the visible rows and, if some were cut, how many.
pub fn visible_rows(view: &View) -> (&[Row], usize) {
    if view.rows.len() > MAX_ROWS {
        (&view.rows[..MAX_ROWS - 1], view.rows.len() - (MAX_ROWS - 1))
    } else {
        (&view.rows[..], 0)
    }
}

/// Window size for a view at the given scale (1.0 = 96 DPI), with room for
/// the text box while typing.
pub fn size_for(view: &View, typing: bool, scale: f32) -> (i32, i32) {
    let (rows, more) = visible_rows(view);
    let lines = rows.len().max(1) + usize::from(more > 0);
    let chat = chat_lines(view).len();
    let chat_h = if chat > 0 {
        metrics::GAP + metrics::CHAT_ROW * chat as f32
    } else {
        0.0
    };
    let typing_h = if typing {
        metrics::GAP + metrics::TYPE_ROW + metrics::CHAT_ROW
    } else {
        0.0
    };
    let h = metrics::PAD * 2.0 + metrics::HEADER + metrics::ROW * lines as f32 + chat_h + typing_h;
    (
        (metrics::WIDTH * scale).ceil() as i32,
        (h * scale).ceil() as i32,
    )
}

/// Top-left position of a `w`×`h` window in a corner of the work area
/// (`left, top, right, bottom`).
pub fn position(
    corner: Corner,
    work: (i32, i32, i32, i32),
    w: i32,
    h: i32,
    scale: f32,
) -> (i32, i32) {
    let m = (metrics::MARGIN * scale).round() as i32;
    let (l, t, r, b) = work;
    match corner {
        Corner::TopLeft => (l + m, t + m),
        Corner::TopRight => (r - m - w, t + m),
        Corner::BottomLeft => (l + m, b - m - h),
        Corner::BottomRight => (r - m - w, b - m - h),
    }
}

/// A running overlay. Dropping it closes the window.
pub struct Overlay {
    #[cfg(windows)]
    inner: windows::Window,
}

impl Overlay {
    pub fn start(options: Options) -> Result<Overlay> {
        #[cfg(windows)]
        {
            Ok(Overlay {
                inner: windows::Window::start(options)?,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = options;
            bail!("the overlay needs Windows")
        }
    }

    /// Replace what the overlay shows. Cheap: the drawing happens on the
    /// overlay's own thread.
    pub fn show(&self, view: View) {
        #[cfg(windows)]
        self.inner.show(view);
        #[cfg(not(windows))]
        let _ = view;
    }

    /// Make the overlay interactive and let the player type a chat message.
    /// `done` runs on the overlay thread once they press Enter or Esc, or
    /// switch away; focus then returns to the window that had it (the game).
    /// A second call while the box is open is ignored.
    pub fn type_chat(&self, prompt: Prompt, done: impl FnOnce(TypingDone) + Send + 'static) {
        #[cfg(windows)]
        self.inner.type_chat(prompt, Box::new(done));
        #[cfg(not(windows))]
        {
            let _ = prompt;
            done(TypingDone::Cancel);
        }
    }
}

/// Reads chat aloud with the Windows speech voices. Speaking happens on its
/// own thread; messages queue up and are spoken in order.
pub struct Speaker {
    #[cfg(windows)]
    inner: speech::Speaker,
}

impl Speaker {
    /// `rate` from -10 (slow) to 10 (fast), `volume` 0 to 100.
    pub fn start(rate: i32, volume: u16) -> Result<Speaker> {
        #[cfg(windows)]
        {
            Ok(Speaker {
                inner: speech::Speaker::start(rate.clamp(-10, 10), volume.min(100))?,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (rate, volume);
            bail!("text-to-speech needs Windows")
        }
    }

    pub fn say(&self, text: &str) {
        #[cfg(windows)]
        self.inner.say(text);
        #[cfg(not(windows))]
        let _ = text;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(n: usize) -> View {
        View {
            title: "Op Night/Wing Alpha".into(),
            rows: (0..n)
                .map(|i| Row {
                    name: format!("Pilot {i}"),
                    speaking: false,
                    is_me: i == 0,
                    away: false,
                })
                .collect(),
            chat: vec![],
        }
    }

    #[test]
    fn chat_lines_are_short_and_newest_last() {
        let mut v = view(2);
        let plain = size_for(&v, false, 1.0);
        for i in 0..6 {
            v.chat.push(ChatLine {
                tag: "GRP".into(),
                from: "Ann".into(),
                text: format!("message {i} that goes on and on until it cannot fit"),
            });
        }
        let lines = chat_lines(&v);
        assert_eq!(lines.len(), MAX_CHAT_LINES);
        assert!(lines[3].starts_with("GRP Ann: message 5"));
        assert!(
            lines
                .iter()
                .all(|l| l.chars().count() <= 44 && l.ends_with('…'))
        );
        let with_chat = size_for(&v, false, 1.0);
        assert_eq!(with_chat.0, plain.0);
        assert_eq!(
            with_chat.1 - plain.1,
            (metrics::GAP + metrics::CHAT_ROW * 4.0) as i32
        );
    }

    #[test]
    fn typing_box() {
        let mut t = Typing::new(Prompt {
            targets: vec!["GRP Alpha".into(), "CMD".into(), "OP".into()],
            selected: 9,
        });
        assert_eq!(t.prompt.selected, 0);
        assert_eq!(t.key(TypingKey::Enter), Some(TypingDone::Cancel));
        for c in "hi\u{7}  there".chars() {
            assert_eq!(t.key(TypingKey::Char(c)), None);
        }
        t.key(TypingKey::Backspace);
        assert_eq!(t.text, "hi  ther");
        assert_eq!(t.line(), "GRP Alpha: hi  ther_");
        t.key(TypingKey::Tab { back: true });
        assert_eq!(t.prompt.selected, 2);
        t.key(TypingKey::Tab { back: false });
        t.key(TypingKey::Tab { back: false });
        assert_eq!(
            t.key(TypingKey::Enter),
            Some(TypingDone::Send(Typed {
                target: 1,
                text: "hi  ther".into()
            }))
        );
        assert_eq!(t.key(TypingKey::Escape), Some(TypingDone::Cancel));
        for _ in 0..MAX_TYPED + 10 {
            t.key(TypingKey::Char('x'));
        }
        assert_eq!(t.text.chars().count(), MAX_TYPED);
        let line = t.line();
        assert!(line.starts_with("CMD: …x") && line.ends_with("x_"));
        assert_eq!(line.chars().count(), 44);
        let v = view(2);
        assert_eq!(
            size_for(&v, true, 1.0).1 - size_for(&v, false, 1.0).1,
            (metrics::GAP + metrics::TYPE_ROW + metrics::CHAT_ROW) as i32
        );
    }

    #[test]
    fn corners_parse() {
        assert_eq!("top-right".parse::<Corner>().unwrap(), Corner::TopRight);
        assert_eq!("Bottom_Left".parse::<Corner>().unwrap(), Corner::BottomLeft);
        assert!("middle".parse::<Corner>().is_err());
        assert_eq!(Corner::BottomRight.to_string(), "bottom-right");
    }

    #[test]
    fn long_rosters_are_cut() {
        let v = view(30);
        let (rows, more) = visible_rows(&v);
        assert_eq!(rows.len(), MAX_ROWS - 1);
        assert_eq!(more, 30 - (MAX_ROWS - 1));
        let v = view(3);
        assert_eq!(visible_rows(&v), (&v.rows[..], 0));
    }

    #[test]
    fn opacity_and_exact_position() {
        assert_eq!(alpha(1.0), 255);
        assert_eq!(alpha(0.5), 128);
        assert_eq!(alpha(0.0), alpha(MIN_OPACITY));
        assert_eq!(alpha(7.0), 255);
        assert_eq!(alpha(f32::NAN), 255);
        let work = (0, 0, 1920, 1040);
        let mut o = Options::default();
        assert_eq!(o.place(work, 240, 88, 1.0), (16, 16));
        o.at = Some((1500, 300));
        assert_eq!(o.place(work, 240, 88, 1.0), (1500, 300));
    }

    #[test]
    fn size_and_position() {
        assert_eq!(size_for(&view(2), false, 1.0), (240, 8 * 2 + 24 + 24 * 2));
        assert_eq!(size_for(&view(0), false, 1.0), (240, 8 * 2 + 24 + 24));
        assert_eq!(size_for(&view(2), false, 1.5), (360, 132));
        let work = (0, 0, 1920, 1040);
        assert_eq!(position(Corner::TopLeft, work, 240, 88, 1.0), (16, 16));
        assert_eq!(
            position(Corner::BottomRight, work, 240, 88, 1.0),
            (1664, 936)
        );
    }
}
