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

use anyhow::{Result, bail};
use std::str::FromStr;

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
}

/// Lines to draw: the visible rows and, if some were cut, how many.
pub fn visible_rows(view: &View) -> (&[Row], usize) {
    if view.rows.len() > MAX_ROWS {
        (&view.rows[..MAX_ROWS - 1], view.rows.len() - (MAX_ROWS - 1))
    } else {
        (&view.rows[..], 0)
    }
}

/// Window size for a view at the given scale (1.0 = 96 DPI).
pub fn size_for(view: &View, scale: f32) -> (i32, i32) {
    let (rows, more) = visible_rows(view);
    let lines = rows.len().max(1) + usize::from(more > 0);
    let chat = chat_lines(view).len();
    let chat_h = if chat > 0 {
        metrics::GAP + metrics::CHAT_ROW * chat as f32
    } else {
        0.0
    };
    let h = metrics::PAD * 2.0 + metrics::HEADER + metrics::ROW * lines as f32 + chat_h;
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
                })
                .collect(),
            chat: vec![],
        }
    }

    #[test]
    fn chat_lines_are_short_and_newest_last() {
        let mut v = view(2);
        let plain = size_for(&v, 1.0);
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
        let with_chat = size_for(&v, 1.0);
        assert_eq!(with_chat.0, plain.0);
        assert_eq!(
            with_chat.1 - plain.1,
            (metrics::GAP + metrics::CHAT_ROW * 4.0) as i32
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
        assert_eq!(size_for(&view(2), 1.0), (240, 8 * 2 + 24 + 24 * 2));
        assert_eq!(size_for(&view(0), 1.0), (240, 8 * 2 + 24 + 24));
        assert_eq!(size_for(&view(2), 1.5), (360, 132));
        let work = (0, 0, 1920, 1040);
        assert_eq!(position(Corner::TopLeft, work, 240, 88, 1.0), (16, 16));
        assert_eq!(
            position(Corner::BottomRight, work, 240, 88, 1.0),
            (1664, 936)
        );
    }
}
