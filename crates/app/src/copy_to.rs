//! “Copy to…”: choosing a connection, and a folder on it.

use std::sync::Arc;

use anyhow::Result;
use drive_core::{Entry, Provider, transfer::Target};
use gpui::{
    AnyElement, Context, Entity, IntoElement, Render, SharedString, Task, Window, div, prelude::*,
    px,
};
use gpui_component::{WindowExt, scroll::ScrollableElement};

use crate::{
    browser::Source,
    dialogs, runtime,
    settings::Settings,
    sort::Sort,
    theme::Colors,
    transfers,
    ui::{Look, button, entry_icon, icon, spinner},
    workspace::Workspace,
};

struct CopyTo {
    workspace: Entity<Workspace>,
    from: Arc<dyn Provider>,
    entries: Vec<Entry>,
    /// The destination: a connection, and the folders from its root to the chosen one.
    source: String,
    provider: Option<Arc<dyn Provider>>,
    path: Vec<Entry>,
    /// What is in the chosen folder, once it is listed.
    folders: Option<Result<Vec<Entry>, SharedString>>,
    /// Only the last one counts: choosing again drops the one before.
    _job: Task<()>,
}

/// Starts in the folder the files are in.
pub fn open(
    workspace: Entity<Workspace>,
    source: Source,
    from: Arc<dyn Provider>,
    entries: Vec<Entry>,
    path: Vec<Entry>,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    if entries.is_empty() {
        return;
    }
    let title = format!("Copy {} to", transfers::describe(&entries));
    let view = cx.new(|cx| {
        let mut this = CopyTo {
            workspace,
            provider: Some(from.clone()),
            from,
            entries,
            source: source.id,
            path: vec![],
            folders: None,
            _job: Task::ready(()),
        };
        this.go(path, cx);
        this
    });
    window.open_dialog(cx, move |dialog, _, cx| {
        let ready = view.read(cx).target().is_some();
        let accept = {
            let view = view.clone();
            move |window: &mut Window, cx: &mut gpui::App| {
                let this = view.read(cx);
                let Some(to) = this.target() else { return };
                let (from, entries) = (this.from.clone(), this.entries.clone());
                dialogs::close(window, cx);
                transfers::copy(from, entries, to, window, cx);
            }
        };
        let on_ok = accept.clone();
        let buttons = vec![
            button("no", "Cancel", Look::Plain, cx)
                .on_click(|_, window, cx| dialogs::close(window, cx))
                .into_any_element(),
            button("yes", "Copy here", Look::Primary, cx)
                .when(!ready, |b| b.opacity(0.5))
                .on_click(move |_, window, cx| accept(window, cx))
                .into_any_element(),
        ];
        dialogs::frame(dialog, title.clone(), 620., view.clone(), buttons, cx).on_ok(
            move |_, window, cx| {
                on_ok(window, cx);
                false
            },
        )
    });
}

impl CopyTo {
    /// Where to copy to. Nothing while the folder is not known to exist.
    fn target(&self) -> Option<Target> {
        let provider = self.provider.clone()?;
        matches!(self.folders, Some(Ok(_))).then(|| Target {
            provider,
            path: self.path.iter().map(|e| e.id.clone()).collect(),
        })
    }

    fn choose(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let home = self.workspace.update(cx, |w, cx| w.home(&id, window, cx));
        self.source = id;
        (self.provider, self.path, self.folders) = (None, vec![], None);
        self._job = cx.spawn(async move |this, cx| {
            let home = home.await;
            let _ = this.update(cx, |this, cx| match home {
                Ok((provider, path)) => {
                    this.provider = Some(provider);
                    this.go(path, cx);
                }
                Err(e) => this.show(Err(e), cx),
            });
        });
        self.changed(cx);
    }

    fn go(&mut self, path: Vec<Entry>, cx: &mut Context<Self>) {
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let dir = path.last().map(|e| e.id.clone()).unwrap_or_default();
        self.path = path;
        self.folders = None;
        let list = runtime::run(cx, async move { provider.list(&dir).await });
        self._job = cx.spawn(async move |this, cx| {
            let list = list.await;
            let _ = this.update(cx, |this, cx| this.show(list, cx));
        });
        self.changed(cx);
    }

    fn show(&mut self, list: Result<Vec<Entry>>, cx: &mut Context<Self>) {
        let hidden = cx.global::<Settings>().hidden_files;
        self.folders = Some(match list {
            Ok(mut list) => {
                list.retain(|e| e.is_dir() && (hidden || !e.name.starts_with('.')));
                Sort::default().apply(&mut list);
                Ok(list)
            }
            Err(e) => Err(format!("{e:#}").into()),
        });
        self.changed(cx);
    }

    /// The button is outside this view, in the dialog.
    fn changed(&self, cx: &mut Context<Self>) {
        cx.notify();
        cx.refresh_windows();
    }

    fn crumbs(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = cx.colors().clone();
        let last = self.path.len().saturating_sub(1);
        // The end of a long path says more than its start.
        let skip = self.path.len().saturating_sub(6);
        let crumb = |(i, e): (usize, &Entry)| {
            let path = self.path[..=i].to_vec();
            let hover = p.hover;
            let crumb = div()
                .id(("crumb", i))
                .flex_shrink(if i == last { 0. } else { 1. })
                .min_w(px(20.))
                .max_w(px(200.))
                .px_1()
                .rounded(px(5.))
                .truncate()
                .text_color(if i == last { p.fg } else { p.muted })
                .role(gpui::Role::Button)
                .hover(move |s| s.bg(hover))
                .child(SharedString::from(match i == skip && i > 0 {
                    true => "…".into(),
                    false => e.name.clone(),
                }))
                .on_click(cx.listener(move |this, _, _, cx| this.go(path.clone(), cx)));
            let arrow = icon("chevron-right").size(px(12.)).text_color(p.faint);
            (i > skip)
                .then(|| arrow.into_any_element())
                .into_iter()
                .chain([crumb.into_any_element()])
        };
        self.path
            .iter()
            .enumerate()
            .skip(skip)
            .flat_map(crumb)
            .collect()
    }
}

impl Render for CopyTo {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors().clone();
        let line = |id: gpui::ElementId, on: bool| {
            let hover = p.hover;
            div()
                .id(id)
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .h(px(28.))
                .px_2()
                .rounded(px(7.))
                .role(gpui::Role::Button)
                .when(on, |b| b.bg(p.accent_soft))
                .when(!on, |b| b.hover(move |s| s.bg(hover)))
        };
        let destinations = self.workspace.read(cx).destinations();
        let sources: Vec<_> = destinations
            .into_iter()
            .enumerate()
            .map(|(i, (source, ready))| {
                let on = source.id == self.source;
                line(("source", i).into(), on)
                    .child(icon(source.icon).text_color(source.color.unwrap_or(p.muted)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(if ready { p.fg } else { p.muted })
                            .child(source.name),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose(source.id.clone(), window, cx)
                    }))
            })
            .collect();
        let note = |image: gpui::Svg, text: SharedString, color| {
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .p_4()
                .text_center()
                .text_color(p.muted)
                .child(image.size(px(22.)).text_color(color))
                .child(text)
                .into_any_element()
        };
        // shortcut: draws every folder, use a uniform_list when thousands in one get slow.
        let folders: Vec<AnyElement> = match &self.folders {
            None => vec![note(spinner(), "Loading…".into(), p.faint)],
            Some(Err(e)) => vec![note(icon("triangle-alert"), e.clone(), p.danger)],
            Some(Ok(list)) if list.is_empty() => {
                vec![note(
                    icon("folder-open"),
                    "No folders in here".into(),
                    p.faint,
                )]
            }
            Some(Ok(list)) => list
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let mut path = self.path.clone();
                    path.push(e.clone());
                    let (image, color) = entry_icon(e, cx);
                    line(("folder", i).into(), false)
                        .child(icon(image).size(px(16.)).text_color(color))
                        .child(div().flex_1().min_w_0().truncate().child(e.name.clone()))
                        .child(icon("chevron-right").size(px(12.)).text_color(p.faint))
                        .on_click(cx.listener(move |this, _, _, cx| this.go(path.clone(), cx)))
                        .into_any_element()
                })
                .collect(),
        };
        let crumbs = self.crumbs(cx);
        div()
            .flex()
            .h(px(340.))
            .child(
                div()
                    .id("sources")
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w(px(190.))
                    .h_full()
                    .p_2()
                    .gap_0p5()
                    .border_r_1()
                    .border_color(p.line)
                    .overflow_y_scrollbar()
                    .children(sources),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(px(36.))
                            .px_2()
                            .overflow_hidden()
                            .border_b_1()
                            .border_color(p.line)
                            .children(crumbs),
                    )
                    .child(
                        div()
                            .id("folders")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .p_2()
                            .overflow_y_scrollbar()
                            .children(folders),
                    ),
            )
    }
}
