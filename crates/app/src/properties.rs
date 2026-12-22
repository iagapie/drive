//! The Properties dialog.

use std::sync::Arc;

use drive_core::{Details, Entry, Provider, Usage};
use futures::{StreamExt, channel::mpsc};
use gpui::{
    AnyElement, App, Context, IntoElement, Render, SharedString, Task, Window, div, prelude::*, px,
};
use gpui_component::{Disableable, WindowExt, checkbox::Checkbox, scroll::ScrollableElement};

use crate::{
    browser::Source,
    dialogs, runtime,
    theme::Colors,
    transfers::changed,
    ui::{Look, button, entry_icon, human_size, human_time, icon, kind_text, mode_text},
};

struct Properties {
    provider: Arc<dyn Provider>,
    source: Source,
    entry: Entry,
    trail: Vec<Entry>,
    details: Option<Result<Details, SharedString>>,
    /// What a folder holds so far, and whether that is all.
    usage: (Usage, bool),
    usage_error: Option<SharedString>,
    /// The permissions as edited.
    mode: Option<u32>,
    error: Option<SharedString>,
    /// Closing the dialog stops them.
    _jobs: Vec<Task<()>>,
}

pub fn open(
    provider: Arc<dyn Provider>,
    source: Source,
    entry: Entry,
    trail: Vec<Entry>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = format!("{} properties", entry.name);
    let view = cx.new(|cx| Properties::new(provider, source, entry, trail, cx));
    window.open_dialog(cx, move |dialog, _, cx| {
        let buttons = view.update(cx, |v, cx| v.buttons(cx));
        dialogs::frame(dialog, title.clone(), 460., view.clone(), buttons, cx)
    });
}

impl Properties {
    fn new(
        provider: Arc<dyn Provider>,
        source: Source,
        entry: Entry,
        trail: Vec<Entry>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (p, e) = (provider.clone(), entry.clone());
        let details = runtime::run(cx, async move { p.details(&e).await });
        let mut jobs = vec![cx.spawn(async move |this, cx| {
            let details = details.await.map_err(|e| format!("{e:#}").into());
            let _ = this.update(cx, |this, cx| {
                this.details = Some(details);
                cx.notify();
            });
        })];
        if entry.is_dir() {
            let (tx, mut rx) = mpsc::unbounded();
            let (p, e) = (provider.clone(), entry.clone());
            let usage = runtime::run(cx, async move {
                p.usage(&e, &move |u| drop(tx.unbounded_send(u))).await
            });
            jobs.push(cx.spawn(async move |this, cx| {
                while let Some(mut latest) = rx.next().await {
                    while let Ok(later) = rx.try_recv() {
                        latest = later;
                    }
                    let _ = this.update(cx, |this, cx| {
                        this.usage.0 = latest;
                        cx.notify();
                    });
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(100))
                        .await;
                }
            }));
            jobs.push(cx.spawn(async move |this, cx| {
                let result = usage.await;
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(usage) => this.usage = (usage, true),
                        Err(e) => this.usage_error = Some(format!("{e:#}").into()),
                    }
                    cx.notify();
                });
            }));
        }
        Self {
            provider,
            source,
            mode: entry.mode,
            entry,
            trail,
            details: None,
            usage: Default::default(),
            usage_error: None,
            error: None,
            _jobs: jobs,
        }
    }

    fn editable(&self) -> bool {
        self.entry.mode.is_some() && matches!(&self.details, Some(Ok(d)) if d.can_set_mode)
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mode) = self.mode else { return };
        let (p, e) = (self.provider.clone(), self.entry.clone());
        let job = runtime::run(cx, async move { p.set_mode(&e, mode).await });
        self.error = None;
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    let dir = this.trail.last().map(|e| e.id.clone()).unwrap_or_default();
                    changed(&this.provider, &dir, cx);
                    window.close_dialog(cx);
                }
                Err(e) => {
                    this.error = Some(format!("{e:#}").into());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn buttons(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let changed = self.editable() && self.mode != self.entry.mode;
        let close = button(
            "close",
            if changed { "Cancel" } else { "Close" },
            Look::Plain,
            cx,
        )
        .on_click(|_, window, cx| dialogs::close(window, cx));
        let mut out = vec![close.into_any_element()];
        if changed {
            let apply = button("apply", "Apply", Look::Primary, cx)
                .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx)));
            out.push(apply.into_any_element());
        }
        out
    }

    /// Checkboxes for owner, group and others.
    fn permissions(&self, mode: u32, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let editable = self.editable();
        let cell = || div().w(px(76.)).flex().justify_center();
        let head = div()
            .flex()
            .text_size(px(11.))
            .text_color(p.faint)
            .child(div().flex_1())
            .child(cell().child("Read"))
            .child(cell().child("Write"))
            .child(cell().child(if self.entry.is_dir() { "Enter" } else { "Run" }));
        let lines = ["Owner", "Group", "Others"]
            .into_iter()
            .enumerate()
            .map(|(who, label)| {
                let boxes = (0..3).map(|what| {
                    let bit = 1 << (8 - who * 3 - what);
                    cell().child(
                        Checkbox::new(("mode", who * 3 + what))
                            .checked(mode & bit != 0)
                            .disabled(!editable)
                            .on_click(cx.listener(move |this, on: &bool, window, cx| {
                                let mode = this.mode.unwrap_or(0);
                                this.mode = Some(if *on { mode | bit } else { mode & !bit });
                                cx.notify();
                                // The buttons are drawn by the dialog, not by this view.
                                window.refresh();
                            })),
                    )
                });
                div()
                    .flex()
                    .items_center()
                    .h(px(26.))
                    .child(div().flex_1().child(label))
                    .children(boxes.collect::<Vec<_>>())
            });
        div()
            .mt_2()
            .p_3()
            .rounded(px(10.))
            .bg(p.sunken)
            .child(head)
            .children(lines.collect::<Vec<_>>())
            .child(
                div()
                    .mt_1()
                    .text_size(px(11.))
                    .text_color(p.faint)
                    .child(format!("{}  ·  {:04o}", mode_text(mode), mode)),
            )
    }
}

fn exact(bytes: u64) -> String {
    let human = human_size(bytes);
    if human.ends_with("bytes") || bytes == 1 {
        human
    } else {
        format!("{human} ({bytes} bytes)")
    }
}

impl Render for Properties {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors().clone();
        let e = &self.entry;
        let line = |label: SharedString, value: SharedString| {
            div()
                .flex()
                .gap_3()
                .py_1()
                .child(
                    div()
                        .flex_none()
                        .w(px(110.))
                        .text_color(p.muted)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(value))
                .into_any_element()
        };
        let size: SharedString = if e.is_dir() {
            let (usage, all) = self.usage;
            let count = format!(
                "{} file{}",
                usage.files,
                if usage.files == 1 { "" } else { "s" }
            );
            match (&self.usage_error, all) {
                (Some(error), _) => format!("Could not be added up: {error}").into(),
                (_, true) => format!("{}, {count}", exact(usage.bytes)).into(),
                _ => format!("{}, {count}, still counting…", human_size(usage.bytes)).into(),
            }
        } else {
            match e.size {
                Some(size) => exact(size).into(),
                None => "Unknown".into(),
            }
        };
        let place = std::iter::once(self.source.name.to_string())
            .chain(
                self.trail
                    .iter()
                    .map(|e| e.name.trim_matches('/').to_string()),
            )
            .filter(|n| !n.is_empty())
            .collect::<Vec<_>>()
            .join(" › ");
        let mut lines = vec![
            line("Kind".into(), kind_text(e).into()),
            line("Where".into(), place.into()),
            line("Size".into(), size),
        ];
        if let Some(modified) = e.modified {
            lines.push(line("Modified".into(), human_time(modified).into()));
        }
        match &self.details {
            None => lines.push(line("".into(), "Loading…".into())),
            Some(Err(error)) => lines.push(line("Details".into(), error.clone())),
            Some(Ok(d)) => {
                let owner = d.owner.as_ref().map(|v| ("Owner".to_string(), v.clone()));
                let group = d.group.as_ref().map(|v| ("Group".to_string(), v.clone()));
                for (k, v) in owner
                    .into_iter()
                    .chain(group)
                    .chain(d.extra.iter().cloned())
                {
                    lines.push(line(k.into(), v.into()));
                }
                if !d.grants.is_empty() {
                    lines.push(
                        div()
                            .mt_2()
                            .text_color(p.muted)
                            .child("Access")
                            .into_any_element(),
                    );
                    for (who, what) in &d.grants {
                        lines.push(line(what.clone().into(), who.clone().into()));
                    }
                }
            }
        }
        if let Some(mode) = self.mode {
            lines.push(self.permissions(mode, cx).into_any_element());
        }
        let (image, color) = entry_icon(&self.entry, cx);
        div()
            .id("properties")
            .max_h(px(520.))
            .overflow_y_scrollbar()
            .child(
                div()
                    .p_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .pb_3()
                            .child(icon(image).size(px(34.)).text_color(color))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(self.entry.name.clone()),
                            ),
                    )
                    .children(lines)
                    .children(
                        self.error
                            .clone()
                            .map(|e| div().mt_2().text_color(p.danger).child(e)),
                    ),
            )
    }
}
