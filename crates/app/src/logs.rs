//! The panel that shows what happens on the connections.

use std::{ops::Range, sync::Arc, time::Duration};

use drive_core::journal::{self, Level, Line};
use gpui::{
    ClipboardItem, Context, IntoElement, Render, ScrollStrategy, SharedString, Task,
    UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};
use gpui_component::{ActiveTheme, scroll::ScrollableElement, tooltip::Tooltip};

use crate::{settings::Settings, theme::Colors, ui::icon_button, workspace::ToggleLogs};

const ROW: f32 = 20.;

pub struct Logs {
    lines: Vec<Arc<Line>>,
    scroll: UniformListScrollHandle,
    _news: Task<()>,
}

impl Logs {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut changes = journal::changes();
        let news = cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                if this
                    .update(cx, |this: &mut Self, cx| this.reload(cx))
                    .is_err()
                {
                    return;
                }
                // A busy copy writes many lines; ten times a second is enough to look at.
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
        });
        // The panel may have a new height.
        cx.observe_global::<Settings>(|this: &mut Self, cx| this.reload(cx))
            .detach();
        let mut this = Self {
            lines: vec![],
            scroll: UniformListScrollHandle::new(),
            _news: news,
        };
        this.reload(cx);
        this
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        // Stays at the end, unless the user scrolled up to read something.
        let handle = self.scroll.0.borrow().base_handle.clone();
        let end = handle.max_offset().y + handle.offset().y < px(ROW);
        self.lines = journal::lines();
        if end && !self.lines.is_empty() {
            self.scroll
                .scroll_to_item(self.lines.len() - 1, ScrollStrategy::Bottom);
        }
        cx.notify();
    }

    fn copy(&self, cx: &mut Context<Self>) {
        let text: Vec<_> = self
            .lines
            .iter()
            .map(|l| format!("{} [{}] {}", l.at, l.source, l.text))
            .collect();
        cx.write_to_clipboard(ClipboardItem::new_string(text.join("\n")));
    }

    fn rows(&self, range: Range<usize>, cx: &Context<Self>) -> Vec<impl IntoElement + use<>> {
        let p = cx.colors();
        let zone = jiff::tz::TimeZone::system();
        // The list may be shorter than when it was measured.
        let end = range.end.min(self.lines.len());
        let row = |i: usize| {
            let line = &self.lines[i];
            let text: SharedString = line.text.clone().into();
            let time = line
                .at
                .to_zoned(zone.clone())
                .strftime("%H:%M:%S")
                .to_string();
            div()
                .id(i)
                .flex()
                .w_full()
                .items_center()
                .gap_3()
                .h(px(ROW))
                .px_3()
                .child(div().flex_none().text_color(p.faint).child(time))
                .child(
                    div()
                        .flex_none()
                        .w(px(110.))
                        .truncate()
                        .text_color(p.muted)
                        .child(line.source.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(line.level == Level::Error, |b| b.text_color(p.danger))
                        .child(text.clone()),
                )
                .when(line.level == Level::Error, |b| {
                    b.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
                })
        };
        (range.start.min(end)..end).map(row).collect()
    }
}

impl Render for Logs {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors().clone();
        let empty = self.lines.is_empty();
        let list = uniform_list(
            "lines",
            self.lines.len(),
            cx.processor(|this, range, _, cx| this.rows(range, cx)),
        )
        .size_full()
        .track_scroll(&self.scroll);
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(p.panel)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .h(px(32.))
                    .pl_3()
                    .pr_1p5()
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .child(div().flex_1().child("Logs"))
                    .child(
                        icon_button("copy-logs", "copy", "Copy all", !empty, cx)
                            .size(px(24.))
                            .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
                    )
                    .child(
                        icon_button("clear-logs", "trash", "Clear", !empty, cx)
                            .size(px(24.))
                            .on_click(|_, _, _| journal::clear()),
                    )
                    .child(
                        icon_button("close-logs", "x", "Hide logs", true, cx)
                            .size(px(24.))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(ToggleLogs), cx)
                            }),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(11.))
                    .child(list)
                    .vertical_scrollbar(&self.scroll)
                    .when(empty, |b| {
                        b.child(
                            div()
                                .px_3()
                                .text_color(p.faint)
                                .child("Nothing happened yet."),
                        )
                    }),
            )
    }
}
