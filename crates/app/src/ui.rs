//! Small pieces of interface used everywhere, in Quire's proportions.

use std::time::{Duration, Instant};

use drive_core::Entry;
use gpui::{
    AnyElement, App, ClickEvent, ElementId, Hsla, SharedString, Stateful, Svg, TimedTransformation,
    Transformation, Window, div, prelude::*, px, svg,
};
use gpui_component::{Icon, tooltip::Tooltip};

use crate::{sort::extension, theme::Colors};

/// How far something is open, while it opens or closes: 0 is closed, 1 is open.
pub struct Slide {
    from: f32,
    to: f32,
    since: Option<Instant>,
}

impl Slide {
    pub fn new(open: bool) -> Self {
        let to = f32::from(u8::from(open));
        Self {
            from: to,
            to,
            since: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.to == 1.
    }

    /// Starts from where it is, also half way.
    pub fn set(&mut self, open: bool, cx: &App) {
        self.from = self.at(cx);
        self.to = f32::from(u8::from(open));
        self.since = Some(cx.background_executor().now());
    }

    pub fn at(&self, cx: &App) -> f32 {
        const TIME: Duration = Duration::from_millis(200);
        let passed = match self.since {
            Some(since) if !cx.reduce_motion() => cx.background_executor().now() - since,
            _ => TIME,
        };
        if passed >= TIME {
            return self.to;
        }
        let left = 1. - passed.as_secs_f32() / TIME.as_secs_f32();
        self.to + (self.from - self.to) * left.powi(3)
    }

    /// The same, and draws the view again until it is there.
    pub fn step(&self, window: &Window, cx: &App) -> f32 {
        let at = self.at(cx);
        if at != self.to {
            window.request_animation_frame();
        }
        at
    }
}

/// A Lucide icon by name.
pub fn icon(name: &str) -> Svg {
    svg()
        .path(format!("icons/{name}.svg"))
        .size(px(15.))
        .flex_none()
}

/// Turns while something is loading.
pub fn spinner() -> Svg {
    let turn = TimedTransformation::rotation(Duration::from_secs(1), Transformation::default());
    icon("loader-circle").with_timed_transformation(turn)
}

/// An icon for a menu item, which would make it smaller.
pub fn menu_icon(name: &str) -> Icon {
    Icon::empty()
        .path(format!("icons/{name}.svg"))
        .size(px(15.))
}

/// The icon of a file or folder, and its color.
pub fn entry_icon(e: &Entry, cx: &App) -> (&'static str, Hsla) {
    let p = cx.colors();
    if e.is_dir() {
        return (if e.link { "folder-symlink" } else { "folder" }, p.accent);
    }
    let name = match e
        .mime
        .as_deref()
        .and_then(|m| m.strip_prefix("application/vnd.google-apps."))
    {
        Some("document") => "file-text",
        Some("spreadsheet") => "file-spreadsheet",
        Some("presentation") => "file-chart-pie",
        _ => match extension(e).as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" | "heic"
            | "ico" | "avif" => "file-image",
            "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v" => "file-play",
            "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" => "file-music",
            "zip" | "gz" | "tgz" | "xz" | "bz2" | "zst" | "7z" | "rar" | "tar" | "dmg" | "iso"
            | "deb" | "rpm" | "jar" => "file-archive",
            "csv" | "tsv" | "xls" | "xlsx" | "ods" => "file-spreadsheet",
            "json" | "toml" | "yaml" | "yml" | "xml" => "file-braces",
            "rs" | "go" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "java"
            | "rb" | "php" | "html" | "css" | "sql" | "swift" | "kt" => "file-code",
            "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" => "file-terminal",
            "pem" | "key" | "pub" | "crt" | "cer" | "p12" => "file-key",
            "ppt" | "pptx" | "odp" => "file-chart-pie",
            "txt" | "md" | "pdf" | "doc" | "docx" | "odt" | "rtf" | "log" => "file-text",
            _ if e.link => "file-symlink",
            _ => "file",
        },
    };
    (name, p.muted)
}

/// A square button with only an icon; `tip` is also its name for screen readers.
pub fn icon_button(
    id: impl Into<ElementId>,
    name: &str,
    tip: impl Into<SharedString>,
    enabled: bool,
    cx: &App,
) -> Stateful<gpui::Div> {
    let p = cx.colors();
    let tip = tip.into();
    let (hover, active) = (p.hover, p.active);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded(px(8.))
        .role(gpui::Role::Button)
        .aria_label(tip.clone())
        .child(icon(name).text_color(if enabled {
            p.muted
        } else {
            p.faint.opacity(0.5)
        }))
        .when(enabled, |b| {
            b.hover(move |s| s.bg(hover)).active(move |s| s.bg(active))
        })
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
}

#[derive(Clone, Copy, PartialEq)]
pub enum Look {
    Primary,
    Plain,
    Danger,
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    look: Look,
    cx: &App,
) -> Stateful<gpui::Div> {
    let p = cx.colors();
    let label = label.into();
    let (bg, fg, line) = match look {
        Look::Primary => (p.accent, p.accent_fg, p.accent),
        Look::Danger => (p.danger, gpui::white(), p.danger),
        Look::Plain => (p.raised, p.fg, p.line_strong),
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_1p5()
        .h(px(30.))
        .px_3()
        .rounded(px(8.))
        .border_1()
        .border_color(line)
        .bg(bg)
        .text_color(fg)
        .font_weight(gpui::FontWeight::MEDIUM)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .hover(|s| s.opacity(0.88))
        .active(|s| s.opacity(0.75))
        .child(label)
}

/// A row of choices of which one is on.
pub fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(T, &'static str, &'static str)],
    current: T,
    cx: &App,
    choose: impl Fn(T, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let p = cx.colors();
    div()
        .flex()
        .flex_none()
        .p(px(2.))
        .gap(px(2.))
        .rounded(px(9.))
        .border_1()
        .border_color(p.line)
        .bg(p.sunken)
        .children(options.iter().enumerate().map(|(i, &(value, name, tip))| {
            let (on, choose, hover) = (value == current, choose.clone(), p.hover);
            div()
                .id((id, i))
                .flex()
                .items_center()
                .justify_center()
                .h(px(22.))
                .w(px(28.))
                .rounded(px(7.))
                .border_1()
                .border_color(if on {
                    p.line_strong
                } else {
                    gpui::transparent_black()
                })
                .when(on, |b| b.bg(p.raised))
                .when(!on, |b| b.hover(move |s| s.bg(hover)))
                .role(gpui::Role::Button)
                .aria_label(tip)
                .aria_selected(on)
                .child(
                    icon(name)
                        .size(px(14.))
                        .text_color(if on { p.fg } else { p.muted }),
                )
                .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                .on_click(move |e, window, cx| choose(value, e, window, cx))
        }))
        .into_any_element()
}

pub fn separator(cx: &App) -> gpui::Div {
    div()
        .flex_none()
        .w(px(1.))
        .h(px(16.))
        .mx_1()
        .bg(cx.colors().line)
}

/// `1.4 MB`; in powers of 1000, like the file managers of macOS and Linux.
pub fn human_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "bytes";
    for next in ["KB", "MB", "GB", "TB", "PB"] {
        // What would be rounded to 1000 belongs to the next unit.
        if value < 999.5 {
            break;
        }
        value /= 1000.;
        unit = next;
    }
    match unit {
        "bytes" if bytes == 1 => "1 byte".into(),
        "bytes" => format!("{bytes} bytes"),
        _ if value < 9.95 => format!("{value:.1} {unit}"),
        _ => format!("{value:.0} {unit}"),
    }
}

pub fn human_time(seconds: i64) -> String {
    let Ok(t) = jiff::Timestamp::from_second(seconds) else {
        return String::new();
    };
    t.to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
}

/// `rwxr-xr-x`, with the setuid, setgid and sticky bits where `ls` puts them.
pub fn mode_text(mode: u32) -> String {
    let mut out: Vec<char> = (0..9)
        .map(|i| {
            if mode >> (8 - i) & 1 == 1 {
                ['r', 'w', 'x'][i % 3]
            } else {
                '-'
            }
        })
        .collect();
    for (bit, at, on) in [(0o4000, 2, 's'), (0o2000, 5, 's'), (0o1000, 8, 't')] {
        if mode & bit != 0 {
            out[at] = if out[at] == 'x' {
                on
            } else {
                on.to_ascii_uppercase()
            };
        }
    }
    out.into_iter().collect()
}

pub fn kind_text(e: &Entry) -> String {
    let ext = extension(e);
    match (e.is_dir(), e.link) {
        (true, true) => "Link to folder".into(),
        (true, false) => "Folder".into(),
        (false, true) => "Link".into(),
        _ if ext.is_empty() || ext.len() > 8 => "File".into(),
        _ => format!("{} file", ext.to_uppercase()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        for (bytes, text) in [
            (0, "0 bytes"),
            (1, "1 byte"),
            (999, "999 bytes"),
            (1_000, "1.0 KB"),
            (9_960, "10 KB"),
            (999_600, "1.0 MB"),
            (1_400_000_000, "1.4 GB"),
        ] {
            assert_eq!(human_size(bytes), text);
        }
        assert_eq!(mode_text(0o755), "rwxr-xr-x");
        assert_eq!(mode_text(0o4640), "rwSr-----");
        assert_eq!(mode_text(0o1777), "rwxrwxrwt");
    }
}
