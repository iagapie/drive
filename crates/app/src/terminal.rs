//! A terminal on the server of a connection.

use std::{cell::RefCell, ops::Range, rc::Rc, sync::Arc};

use alacritty_terminal::{
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionType},
    term::{Config, Term, TermMode, cell::Flags},
    vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb},
};
use drive_core::{
    Provider,
    provider::{Shell, ShellInput},
};
use futures::{StreamExt, channel::mpsc};
use gpui::{
    App, Bounds, ClipboardItem, Context, FocusHandle, Focusable, FontStyle, FontWeight, Hsla,
    IntoElement, Keystroke, MouseButton, Pixels, Render, ShapedLine, SharedString,
    StrikethroughStyle, Task, TextRun, UnderlineStyle, Window, canvas, div, fill, outline, point,
    prelude::*, px, size,
};
use gpui_component::ActiveTheme;

use crate::{
    browser::{Copy, Paste},
    runtime,
    theme::Colors,
};

const FONT_SIZE: Pixels = px(13.);
const LINE: Pixels = px(18.);
const PADDING: Pixels = px(10.);

/// Collects what the terminal wants to tell the server.
#[derive(Clone, Default)]
struct Events(Rc<RefCell<Vec<Event>>>);

impl EventListener for Events {
    fn send_event(&self, event: Event) {
        self.0.borrow_mut().push(event);
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Grid {
    cols: usize,
    rows: usize,
}

impl Dimensions for Grid {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct Terminal {
    provider: Arc<dyn Provider>,
    term: Term<Events>,
    parser: Processor,
    events: Events,
    grid: Option<Grid>,
    /// Where the text is, and the size of a character.
    area: (Bounds<Pixels>, Pixels),
    input: Option<mpsc::UnboundedSender<ShellInput>>,
    /// Why there is no session.
    ended: Option<SharedString>,
    /// Lines scrolled that do not make a whole one yet.
    scrolled: f32,
    focus: FocusHandle,
    job: Option<Task<()>>,
}

impl Terminal {
    pub fn new(provider: Arc<dyn Provider>, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let events = Events::default();
        Self {
            provider,
            term: Term::new(
                Config::default(),
                &Grid { cols: 80, rows: 24 },
                events.clone(),
            ),
            parser: Processor::new(),
            events,
            grid: None,
            area: Default::default(),
            input: None,
            ended: None,
            scrolled: 0.,
            focus: cx.focus_handle(),
            job: None,
        }
    }

    /// The first size starts the session.
    fn resize(&mut self, grid: Grid, cx: &mut Context<Self>) {
        if self.grid.replace(grid) == Some(grid) {
            return;
        }
        self.term.resize(grid);
        if self.job.is_none() {
            return self.start(cx);
        }
        self.send(ShellInput::Resize {
            cols: grid.cols as u32,
            rows: grid.rows as u32,
        });
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let Some(grid) = self.grid else { return };
        self.ended = None;
        let provider = self.provider.clone();
        let shell = runtime::run(cx, async move {
            provider.shell(grid.cols as u32, grid.rows as u32).await
        });
        let (tx, mut rx) = mpsc::unbounded();
        self.input = Some(tx);
        self.job = Some(cx.spawn(async move |this, cx| {
            let ended = match shell.await {
                Err(e) => format!("{e:#}").into(),
                Ok(Shell { mut output, input }) => {
                    let _typing = cx.background_spawn(async move {
                        while let Some(data) = rx.next().await {
                            if input.send(data).await.is_err() {
                                break;
                            }
                        }
                    });
                    while let Some(mut data) = output.recv().await {
                        // Everything that is there is drawn once.
                        while data.len() < 1 << 20
                            && let Ok(more) = output.try_recv()
                        {
                            data.extend(more);
                        }
                        if this.update(cx, |this, cx| this.receive(&data, cx)).is_err() {
                            return;
                        }
                    }
                    "The session ended.".into()
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.ended = Some(ended);
                this.input = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn receive(&mut self, data: &[u8], cx: &mut Context<Self>) {
        self.parser.advance(&mut self.term, data);
        // Only answers go back. A server that asks for the clipboard gets nothing.
        for event in self.events.0.take() {
            if let Event::PtyWrite(text) = event {
                self.send(ShellInput::Data(text.into_bytes()));
            }
        }
        cx.notify();
    }

    fn send(&self, input: ShellInput) {
        if let Some(tx) = &self.input {
            let _ = tx.unbounded_send(input);
        }
    }

    fn key(&mut self, key: &Keystroke, cx: &mut Context<Self>) -> bool {
        if self.ended.is_some() {
            if key.key == "enter" {
                self.start(cx);
            }
            return key.key == "enter";
        }
        let Some(data) = encode(key, *self.term.mode()) else {
            return false;
        };
        self.term.selection = None;
        self.term.scroll_display(Scroll::Bottom);
        self.send(ShellInput::Data(data));
        cx.notify();
        true
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.term.selection_to_string().filter(|t| !t.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else {
            return;
        };
        self.send(ShellInput::Data(pasted(&text, *self.term.mode())));
    }

    /// The character under the mouse, and the half of it.
    fn at(&self, mouse: gpui::Point<Pixels>) -> (Point, Side) {
        let (bounds, width) = self.area;
        let grid = self.grid.unwrap_or(Grid { cols: 1, rows: 1 });
        let x = ((mouse.x - bounds.left()) / width.max(px(1.))).clamp(0., grid.cols as f32 - 0.01);
        let y = ((mouse.y - bounds.top()) / LINE).clamp(0., grid.rows as f32 - 1.);
        let line = Line(y as i32 - self.term.grid().display_offset() as i32);
        let side = if x.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        (Point::new(line, Column(x as usize)), side)
    }

    fn scroll(&mut self, lines: f32, cx: &mut Context<Self>) {
        self.scrolled += lines;
        let whole = self.scrolled.trunc();
        self.scrolled -= whole;
        if whole == 0. {
            return;
        }
        // Full-screen programs have no history. They get arrow keys instead.
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            let up = whole > 0.;
            let key = arrow(if up { 'A' } else { 'B' }, *self.term.mode());
            self.send(ShellInput::Data(key.repeat(whole.abs() as usize)));
        } else {
            self.term.scroll_display(Scroll::Delta(whole as i32));
        }
        cx.notify();
    }
}

/// What a key sends, as xterm does it.
// shortcut: no mouse reporting and no input methods, add them when a program or language needs it
fn encode(key: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let m = &key.modifiers;
    if m.platform {
        return None;
    }
    let modifier = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.control as u8;
    let special = |end: char| match modifier {
        1 => arrow(end, mode),
        n => format!("\x1b[1;{n}{end}").into_bytes(),
    };
    let tilde = |code: u8| match modifier {
        1 => format!("\x1b[{code}~").into_bytes(),
        n => format!("\x1b[{code};{n}~").into_bytes(),
    };
    let function = |end: char| match modifier {
        1 => format!("\x1bO{end}").into_bytes(),
        n => format!("\x1b[1;{n}{end}").into_bytes(),
    };
    let escape = |bytes: &[u8]| [if m.alt { &b"\x1b"[..] } else { b"" }, bytes].concat();
    Some(match key.key.as_str() {
        "enter" => escape(b"\r"),
        "tab" if m.shift => b"\x1b[Z".to_vec(),
        "tab" => b"\t".to_vec(),
        "escape" => b"\x1b".to_vec(),
        "backspace" if m.control => b"\x08".to_vec(),
        "backspace" => escape(b"\x7f"),
        "up" => special('A'),
        "down" => special('B'),
        "right" => special('C'),
        "left" => special('D'),
        "home" => special('H'),
        "end" => special('F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => function('P'),
        "f2" => function('Q'),
        "f3" => function('R'),
        "f4" => function('S'),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        // AltGr is Ctrl+Alt on Windows: it types a character rather than a control code.
        name if m.control && !(m.alt && key.key_char.is_some()) => {
            let code = match name {
                "space" | "@" | "2" => 0,
                "[" | "3" => 0x1b,
                "\\" | "4" => 0x1c,
                "]" | "5" => 0x1d,
                "^" | "6" => 0x1e,
                "/" | "_" | "-" | "7" => 0x1f,
                "?" | "8" => 0x7f,
                n if n.len() == 1 && n.as_bytes()[0].is_ascii_alphabetic() => {
                    n.as_bytes()[0] & 0x1f
                }
                _ => return None,
            };
            escape(&[code])
        }
        name => match &key.key_char {
            // On macOS, Option types other characters.
            Some(text) if cfg!(target_os = "macos") => text.clone().into_bytes(),
            Some(text) => escape(text.as_bytes()),
            None if m.alt && name.len() == 1 => escape(name.as_bytes()),
            None => return None,
        },
    })
}

fn arrow(end: char, mode: TermMode) -> Vec<u8> {
    let start = if mode.contains(TermMode::APP_CURSOR) {
        'O'
    } else {
        '['
    };
    format!("\x1b{start}{end}").into_bytes()
}

fn pasted(text: &str, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // Without the escapes, the text cannot end the paste itself and run as typed.
        return format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes();
    }
    text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
}

/// The 16 colors, for dark and light backgrounds.
const DARK: [u32; 16] = [
    0x3f3f46, 0xf87171, 0x4ade80, 0xfacc15, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xd4d4d8, 0x71717a,
    0xfca5a5, 0x86efac, 0xfde047, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xfafafa,
];
const LIGHT: [u32; 16] = [
    0x27272a, 0xdc2626, 0x15803d, 0xa16207, 0x2563eb, 0x9333ea, 0x0e7490, 0x71717a, 0x52525b,
    0xb91c1c, 0x166534, 0x854d0e, 0x1d4ed8, 0x7e22ce, 0x155e75, 0x18181b,
];

struct Look {
    dark: bool,
    fg: Hsla,
    bg: Hsla,
}

impl Look {
    fn index(&self, i: u8) -> Hsla {
        let hex = match i {
            0..16 => (if self.dark { DARK } else { LIGHT })[i as usize],
            16..232 => {
                let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * n as u32 };
                let i = i - 16;
                level(i / 36) << 16 | level(i / 6 % 6) << 8 | level(i % 6)
            }
            _ => (8 + 10 * (i as u32 - 232)) * 0x10101,
        };
        gpui::rgb(hex).into()
    }

    fn color(&self, color: Color) -> Hsla {
        use NamedColor as N;
        match color {
            Color::Spec(Rgb { r, g, b }) => {
                gpui::rgb((r as u32) << 16 | (g as u32) << 8 | b as u32).into()
            }
            Color::Indexed(i) => self.index(i),
            Color::Named(N::Background) => self.bg,
            Color::Named(n) if (n as usize) < 16 => self.index(n as u8),
            Color::Named(n)
                if (N::DimBlack as usize..=N::DimWhite as usize).contains(&(n as usize)) =>
            {
                self.index((n as usize - N::DimBlack as usize) as u8)
                    .opacity(0.7)
            }
            Color::Named(N::DimForeground) => self.fg.opacity(0.7),
            Color::Named(_) => self.fg,
        }
    }
}

/// Cells that look the same, next to each other.
#[derive(PartialEq, Clone)]
struct Style {
    fg: Hsla,
    bg: Option<Hsla>,
    flags: Flags,
}

struct Piece {
    row: usize,
    cols: Range<usize>,
    text: String,
    style: Style,
}

struct Screen {
    pieces: Vec<(Piece, Option<ShapedLine>)>,
    cursor: Option<(usize, usize, CursorShape)>,
}

impl Terminal {
    fn pieces(&self, look: &Look, selected: Hsla) -> Vec<Piece> {
        let content = self.term.renderable_content();
        let drawn = Flags::BOLD | Flags::ITALIC | Flags::ALL_UNDERLINES | Flags::STRIKEOUT;
        let mut out: Vec<Piece> = Vec::new();
        for cell in content.display_iter {
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let (row, col) = (
                (cell.point.line.0 + content.display_offset as i32) as usize,
                cell.point.column.0,
            );
            let (mut fg, mut bg) = (cell.fg, cell.bg);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            // Bold text uses the bright colors, as everywhere.
            if let (true, Color::Named(n)) = (cell.flags.contains(Flags::BOLD), fg)
                && (n as usize) < 8
            {
                fg = Color::Named(n.to_bright());
            }
            let mut style = Style {
                fg: look.color(fg),
                bg: (bg != Color::Named(NamedColor::Background)).then(|| look.color(bg)),
                flags: cell.flags & drawn,
            };
            if cell.flags.contains(Flags::DIM) {
                style.fg = style.fg.opacity(0.7);
            }
            if content.selection.is_some_and(|s| s.contains(cell.point)) {
                style.bg = Some(selected);
            }
            let wide = cell.flags.contains(Flags::WIDE_CHAR);
            let hidden = cell.flags.contains(Flags::HIDDEN);
            let extra = cell.zerowidth().unwrap_or_default();
            let end = col + 1 + wide as usize;
            // Wide and combined characters stay alone, so that the rest keeps to the grid.
            let alone = wide || !extra.is_empty() || !cell.c.is_ascii();
            let joined = out.last_mut().filter(|p| {
                !alone && p.row == row && p.cols.end == col && p.style == style && p.text.is_ascii()
            });
            let c = if hidden || cell.c.is_control() {
                ' '
            } else {
                cell.c
            };
            match joined {
                Some(piece) => {
                    piece.text.push(c);
                    piece.cols.end = end;
                }
                None => {
                    let text = std::iter::once(c).chain(extra.iter().copied()).collect();
                    out.push(Piece {
                        row,
                        cols: col..end,
                        text,
                        style,
                    });
                }
            }
        }
        out
    }

    fn screen(&self, width: Pixels, window: &Window, cx: &App) -> Screen {
        let p = cx.colors();
        let look = Look {
            dark: cx.theme().mode.is_dark(),
            fg: p.fg,
            bg: p.bg,
        };
        let font = gpui::font(cx.theme().mono_font_family.clone());
        let shape = |piece: &Piece| {
            let flags = piece.style.flags;
            if piece.text.trim().is_empty()
                && !flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
            {
                return None;
            }
            let mut font = font.clone();
            if flags.contains(Flags::BOLD) {
                font.weight = FontWeight::BOLD;
            }
            if flags.contains(Flags::ITALIC) {
                font.style = FontStyle::Italic;
            }
            let color = piece.style.fg;
            let run = TextRun {
                len: piece.text.len(),
                font,
                color,
                background_color: None,
                underline: flags
                    .intersects(Flags::ALL_UNDERLINES)
                    .then(|| UnderlineStyle {
                        thickness: px(1.),
                        color: Some(color),
                        wavy: flags.contains(Flags::UNDERCURL),
                    }),
                strikethrough: flags
                    .contains(Flags::STRIKEOUT)
                    .then(|| StrikethroughStyle {
                        thickness: px(1.),
                        color: Some(color),
                    }),
            };
            let grid = piece.text.is_ascii().then_some(width);
            Some(window.text_system().shape_line(
                piece.text.clone().into(),
                FONT_SIZE,
                &[run],
                grid,
            ))
        };
        let pieces = self.pieces(&look, p.accent_soft);
        let content = self.term.renderable_content();
        let row = content.cursor.point.line.0 + content.display_offset as i32;
        let shown = content.cursor.shape != CursorShape::Hidden
            && (0..self.grid.map_or(0, |g| g.rows) as i32).contains(&row);
        Screen {
            pieces: pieces
                .into_iter()
                .map(|piece| (shape(&piece), piece))
                .map(|(s, p)| (p, s))
                .collect(),
            cursor: shown.then_some((
                row as usize,
                content.cursor.point.column.0,
                content.cursor.shape,
            )),
        }
    }
}

impl Focusable for Terminal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Terminal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors().clone();
        let (this, focused) = (cx.entity(), self.focus.is_focused(window));
        let screen = canvas(
            move |bounds, window, cx| {
                let font = window
                    .text_system()
                    .resolve_font(&gpui::font(cx.theme().mono_font_family.clone()));
                let width = window
                    .text_system()
                    .ch_advance(font, FONT_SIZE)
                    .unwrap_or(px(8.));
                let grid = Grid {
                    cols: ((bounds.size.width / width) as usize).max(2),
                    rows: ((bounds.size.height / LINE) as usize).max(1),
                };
                this.update(cx, |this, cx| {
                    this.area = (bounds, width);
                    this.resize(grid, cx);
                });
                (this.read(cx).screen(width, window, cx), width)
            },
            move |bounds, (screen, width), window, cx| {
                let at = |row: usize, col: usize| {
                    point(
                        bounds.left() + width * col as f32,
                        bounds.top() + LINE * row as f32,
                    )
                };
                for (piece, _) in &screen.pieces {
                    if let Some(bg) = piece.style.bg {
                        let cells = size(width * piece.cols.len() as f32, LINE);
                        window.paint_quad(fill(
                            Bounds::new(at(piece.row, piece.cols.start), cells),
                            bg,
                        ));
                    }
                }
                if let Some((row, col, shape)) = screen.cursor {
                    let (mut origin, mut cell) = (at(row, col), size(width, LINE));
                    match shape {
                        CursorShape::Beam => cell.width = px(2.),
                        CursorShape::Underline => {
                            origin.y += LINE - px(2.);
                            cell.height = px(2.);
                        }
                        _ => {}
                    }
                    let cell = Bounds::new(origin, cell);
                    window.paint_quad(match focused && shape != CursorShape::HollowBlock {
                        true => fill(cell, p.accent.opacity(0.6)),
                        false => outline(cell, p.accent, gpui::BorderStyle::Solid),
                    });
                }
                for (piece, line) in &screen.pieces {
                    if let Some(line) = line {
                        let origin = at(piece.row, piece.cols.start);
                        let _ = line.paint(origin, LINE, gpui::TextAlign::Left, None, window, cx);
                    }
                }
            },
        )
        .size_full();
        div()
            .key_context("Terminal")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .p(PADDING)
            .cursor_text()
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            .on_key_down(cx.listener(|this, e: &gpui::KeyDownEvent, _, cx| {
                if this.key(&e.keystroke, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    let (at, side) = this.at(e.position);
                    let kind = match e.click_count {
                        1 => SelectionType::Simple,
                        2 => SelectionType::Semantic,
                        _ => SelectionType::Lines,
                    };
                    this.term.selection = Some(Selection::new(kind, at, side));
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &gpui::MouseMoveEvent, _, cx| {
                let (at, side) = this.at(e.position);
                if e.pressed_button == Some(MouseButton::Left)
                    && let Some(selection) = &mut this.term.selection
                {
                    selection.update(at, side);
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, e: &gpui::ScrollEvent, _, cx| {
                this.scroll(e.delta.pixel_delta(LINE).y / LINE, cx);
            }))
            .child(screen)
            .children(self.ended.clone().map(|why| {
                div()
                    .absolute()
                    .left(PADDING)
                    .right(PADDING)
                    .bottom(PADDING)
                    .p_3()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(p.line_strong)
                    .bg(p.float)
                    .child(why)
                    .child(
                        div()
                            .text_color(p.muted)
                            .child("Press Enter to connect again."),
                    )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(key: &str, mode: TermMode) -> String {
        let key = Keystroke::parse_with_os(key, gpui::OperatingSystem::Linux).unwrap();
        String::from_utf8(encode(&key.with_simulated_ime(), mode).unwrap_or_default()).unwrap()
    }

    #[test]
    fn keys_send_what_xterm_sends() {
        let plain = TermMode::empty();
        for (key, data) in [
            ("a", "a"),
            ("enter", "\r"),
            ("ctrl-c", "\x03"),
            ("ctrl-[", "\x1b"),
            ("backspace", "\x7f"),
            ("shift-tab", "\x1b[Z"),
            ("up", "\x1b[A"),
            ("ctrl-right", "\x1b[1;5C"),
            ("delete", "\x1b[3~"),
            ("f5", "\x1b[15~"),
            ("cmd-c", ""),
        ] {
            assert_eq!(sent(key, plain), data, "{key}");
        }
        assert_eq!(sent("up", TermMode::APP_CURSOR), "\x1bOA");
    }

    #[test]
    fn a_paste_cannot_run_itself() {
        assert_eq!(pasted("a\r\nb\n", TermMode::empty()), b"a\rb\r");
        let sneaky = "x\x1b[201~\nrm";
        assert_eq!(
            pasted(sneaky, TermMode::BRACKETED_PASTE),
            b"\x1b[200~x[201~\nrm\x1b[201~"
        );
    }
}
