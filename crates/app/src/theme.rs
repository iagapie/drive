//! Quire's look. Its glass panels blur a colorful background; GPUI cannot blur inside a
//! window, but that background is made of soft gradients, so plain translucent panels over
//! a picture of it come out the same. Menus and dialogs float over text, which must not show
//! through: they are almost opaque.

use std::sync::Arc;

use gpui::{App, Global, Hsla, Image, ImageFormat, Rgba, WindowAppearance, px};
use gpui_component::{ActiveTheme, Theme, ThemeMode};

use crate::settings::{Appearance, Settings};

#[derive(Clone)]
pub struct Palette {
    pub bg: Hsla,
    pub panel: Hsla,
    pub sunken: Hsla,
    pub raised: Hsla,
    pub float: Hsla,
    pub hover: Hsla,
    pub active: Hsla,
    pub line: Hsla,
    pub line_strong: Hsla,
    pub fg: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    pub accent: Hsla,
    pub accent_fg: Hsla,
    pub accent_soft: Hsla,
    pub danger: Hsla,
    pub warn: Hsla,
    pub ok: Hsla,
    pub ambient: Arc<Image>,
}

impl Global for Palette {}

pub trait Colors {
    fn colors(&self) -> &Palette;
}

impl Colors for App {
    fn colors(&self) -> &Palette {
        self.global::<Palette>()
    }
}

/// `0xrrggbb` with an opacity.
fn c(hex: u32, alpha: f32) -> Hsla {
    let mut color: Rgba = gpui::rgb(hex);
    color.a = alpha;
    color.into()
}

fn light() -> Palette {
    Palette {
        bg: c(0xffffff, 0.52),
        panel: c(0xffffff, 0.42),
        sunken: c(0x0f172a, 0.045),
        raised: c(0xffffff, 0.74),
        float: c(0xfdfdfe, 0.95),
        hover: c(0x0f172a, 0.05),
        active: c(0x0f172a, 0.085),
        line: c(0x0f172a, 0.09),
        line_strong: c(0x0f172a, 0.15),
        fg: c(0x18181b, 1.),
        muted: c(0x555561, 1.),
        faint: c(0x8e8e9a, 1.),
        accent: c(0x0d9f6e, 1.),
        accent_fg: c(0xffffff, 1.),
        accent_soft: c(0x0d9f6e, 0.13),
        danger: c(0xdc2626, 1.),
        warn: c(0xd97706, 1.),
        ok: c(0x10b981, 1.),
        ambient: ambient(
            0xe9edf2,
            [
                (0x10b981, 0.34),
                (0x3b82f6, 0.28),
                (0x8b5cf6, 0.26),
                (0xf59e0b, 0.16),
            ],
        ),
    }
}

fn dark() -> Palette {
    Palette {
        bg: c(0x121217, 0.5),
        panel: c(0x1e1f26, 0.42),
        sunken: c(0xffffff, 0.045),
        raised: c(0x282932, 0.74),
        float: c(0x23242b, 0.95),
        hover: c(0xffffff, 0.065),
        active: c(0xffffff, 0.105),
        line: c(0xffffff, 0.085),
        line_strong: c(0xffffff, 0.14),
        fg: c(0xececef, 1.),
        muted: c(0xa5a5b0, 1.),
        faint: c(0x6f6f7a, 1.),
        accent: c(0x34d399, 1.),
        accent_fg: c(0x062b1e, 1.),
        accent_soft: c(0x34d399, 0.15),
        danger: c(0xf87171, 1.),
        warn: c(0xfbbf24, 1.),
        ok: c(0x34d399, 1.),
        ambient: ambient(
            0x0b0c10,
            [
                (0x34d399, 0.22),
                (0x60a5fa, 0.2),
                (0xa78bfa, 0.22),
                (0xfbbf24, 0.09),
            ],
        ),
    }
}

/// Four soft lights in the corners, as a small bitmap the window stretches.
fn ambient(base: u32, lights: [(u32, f32); 4]) -> Arc<Image> {
    const W: usize = 160;
    const H: usize = 100;
    // Center and radii of each light, as fractions of the window.
    const PLACES: [[f32; 4]; 4] = [
        [0., 0., 0.7, 0.6],
        [1., 0., 0.6, 0.55],
        [0.75, 1.1, 0.7, 0.7],
        [0.1, 1., 0.5, 0.5],
    ];
    let rgb = |hex: u32| [hex >> 16 & 255, hex >> 8 & 255, hex & 255].map(|v| v as f32);
    let size = W * H * 3;
    // A 24-bit BMP: 54 bytes of header, then rows of BGR from the bottom up.
    let mut bmp = Vec::with_capacity(54 + size);
    bmp.extend_from_slice(b"BM");
    for v in [54 + size as u32, 0, 54, 40, W as u32, H as u32] {
        bmp.extend_from_slice(&v.to_le_bytes());
    }
    bmp.extend_from_slice(&[1, 0, 24, 0]);
    bmp.extend_from_slice(&[0; 24]);
    for y in (0..H).rev() {
        for x in 0..W {
            let (px, py) = ((x as f32 + 0.5) / W as f32, (y as f32 + 0.5) / H as f32);
            let mut color = rgb(base);
            // The first light is on top.
            for ((hex, alpha), [cx, cy, rx, ry]) in lights.into_iter().zip(PLACES).rev() {
                let distance = ((px - cx) / rx).hypot((py - cy) / ry);
                let a = alpha * (1. - distance / 0.7).max(0.);
                let light = rgb(hex);
                for i in 0..3 {
                    color[i] += (light[i] - color[i]) * a;
                }
            }
            bmp.extend(color.iter().rev().map(|v| v.round() as u8));
        }
    }
    Arc::new(Image::from_bytes(ImageFormat::Bmp, bmp))
}

/// Applies the chosen appearance to the app and to the components it uses.
pub fn apply(cx: &mut App) {
    let dark = match cx.global::<Settings>().appearance {
        Appearance::Light => false,
        Appearance::Dark => true,
        Appearance::System => matches!(
            cx.window_appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    };
    let p = if dark { self::dark() } else { light() };
    Theme::change(
        if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        },
        None,
        cx,
    );
    Theme::update(cx, |theme| {
        // The unit of all paddings, and of the text and the items of menus.
        theme.font_size = px(16.);
        theme.radius = px(8.);
        theme.radius_lg = px(14.);
        let t = &mut theme.colors;
        t.background = p.float;
        t.foreground = p.fg;
        t.border = p.line;
        t.input = p.line_strong;
        t.ring = p.accent;
        t.caret = p.accent;
        t.selection = p.accent.opacity(0.3);
        t.muted = p.sunken;
        t.muted_foreground = p.muted;
        // Menus highlight the item under the pointer with the accent, as Quire does.
        t.accent = p.accent;
        t.accent_foreground = p.accent_fg;
        t.popover = p.float;
        t.popover_foreground = p.fg;
        t.primary = p.accent;
        t.primary_hover = p.accent.opacity(0.9);
        t.primary_active = p.accent.opacity(0.8);
        t.primary_foreground = p.accent_fg;
        t.danger = p.danger;
        t.success = p.ok;
        t.warning = p.warn;
        t.progress_bar = p.accent;
        t.switch = p.line_strong;
        t.scrollbar = gpui::transparent_black();
        t.scrollbar_thumb = p.fg.opacity(0.18);
        t.scrollbar_thumb_hover = p.fg.opacity(0.32);
        t.overlay = gpui::black().opacity(if dark { 0.45 } else { 0.25 });
        t.title_bar = gpui::transparent_black();
        t.title_bar_border = p.line;
        t.drop_target = p.accent_soft;
    });
    cx.set_global(p);
    let _ = cx.theme();
    cx.refresh_windows();
}
