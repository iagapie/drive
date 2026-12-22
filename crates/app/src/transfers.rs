//! Copies in progress, their panel, and the word that a folder changed.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use async_trait::async_trait;
use drive_core::{
    Entry, Provider, Usage,
    transfer::{self, CancellationToken, Choice, Observer, Summary, Target},
};
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
};
use gpui::{
    App, Context, Entity, EventEmitter, Global, IntoElement, Render, SharedString, Window, div,
    prelude::*, px, relative,
};
use gpui_component::{WindowExt, notification::Notification};

use crate::{
    dialogs, runtime,
    theme::Colors,
    ui::{human_size, icon, icon_button},
};

/// Something in a folder is no longer as it was listed.
pub struct Changed {
    pub provider: Arc<dyn Provider>,
    pub dir: String,
}

pub struct Transfers {
    list: Vec<Transfer>,
    next: usize,
}

impl EventEmitter<Changed> for Transfers {}

/// The one list of transfers, for every window and tab.
pub struct Hub(pub Entity<Transfers>);
impl Global for Hub {}

pub fn hub(cx: &App) -> Entity<Transfers> {
    cx.global::<Hub>().0.clone()
}

/// Tells every tab that shows the folder to list it again.
pub fn changed(provider: &Arc<dyn Provider>, dir: &str, cx: &mut App) {
    let event = Changed {
        provider: provider.clone(),
        dir: dir.into(),
    };
    hub(cx).update(cx, |_, cx| cx.emit(event));
}

struct Transfer {
    id: usize,
    title: SharedString,
    progress: Arc<Mutex<Progress>>,
    cancel: CancellationToken,
    started: Instant,
    /// Set when it ended with something to tell.
    problem: Option<SharedString>,
}

#[derive(Clone, Default)]
struct Progress {
    name: String,
    done: Usage,
    total: Option<Usage>,
}

struct Ask {
    name: String,
    folder: bool,
    /// The answer, and whether it is for all the rest too.
    reply: oneshot::Sender<Option<(Choice, bool)>>,
}

/// Carries what the copy engine reports from its thread to the interface.
struct Bridge {
    progress: Arc<Mutex<Progress>>,
    ask: mpsc::UnboundedSender<Ask>,
    always: Mutex<Option<Choice>>,
}

#[async_trait]
impl Observer for Bridge {
    fn progress(&self, name: &str, done: Usage) {
        let mut p = self.progress.lock().unwrap();
        p.done = done;
        if p.name != name {
            p.name = name.into();
        }
    }

    fn total(&self, total: Usage) {
        self.progress.lock().unwrap().total = Some(total);
    }

    async fn conflict(&self, name: &str, folder: bool) -> Option<Choice> {
        if let Some(choice) = *self.always.lock().unwrap() {
            return Some(choice);
        }
        let (reply, answer) = oneshot::channel();
        self.ask
            .unbounded_send(Ask {
                name: name.into(),
                folder,
                reply,
            })
            .ok()?;
        let (choice, all) = answer.await.ok()??;
        if all {
            *self.always.lock().unwrap() = Some(choice);
        }
        Some(choice)
    }
}

/// `photo.jpg`, or `3 items`.
pub fn describe(entries: &[Entry]) -> String {
    match entries {
        [one] => format!("“{}”", one.name),
        many => format!("{} items", many.len()),
    }
}

/// Copies entries into a folder, in the background.
pub fn copy(
    from: Arc<dyn Provider>,
    entries: Vec<Entry>,
    to: Target,
    window: &mut Window,
    cx: &mut App,
) {
    let (provider, dir) = (
        to.provider.clone(),
        to.path.last().cloned().unwrap_or_default(),
    );
    let title = format!("Copying {}", describe(&entries));
    let work =
        async move |observer, cancel| transfer::copy(&from, &entries, &to, observer, cancel).await;
    start(title, work, window, cx, move |result, _, cx| {
        changed(&provider, &dir, cx);
        match result {
            Ok(Summary { failed, .. }) if !failed.is_empty() => {
                let shown = failed
                    .iter()
                    .take(5)
                    .map(|(name, why)| format!("{name}: {why}"));
                let mut text = shown.collect::<Vec<_>>().join("\n");
                if failed.len() > 5 {
                    text += &format!("\n… and {} more", failed.len() - 5);
                }
                Some(format!("{} not copied\n{text}", failed.len()))
            }
            Ok(_) => None,
            Err(e) => Some(format!("{e:#}")),
        }
    });
}

/// Gets local paths for entries, downloading copies when they are elsewhere.
pub fn stage(
    from: Arc<dyn Provider>,
    entries: Vec<Entry>,
    window: &mut Window,
    cx: &mut App,
    then: impl FnOnce(Vec<PathBuf>, &mut Window, &mut App) + 'static,
) {
    if let Some(paths) = entries.iter().map(|e| from.local_path(e)).collect() {
        return then(paths, window, cx);
    }
    let title = format!("Downloading {}", describe(&entries));
    let work =
        async move |observer, cancel| transfer::stage(&from, &entries, observer, cancel).await;
    start(
        title,
        work,
        window,
        cx,
        move |result, window, cx| match result {
            Ok(paths) => {
                then(paths, window, cx);
                None
            }
            Err(e) => Some(format!("{e:#}")),
        },
    );
}

/// Runs one job and shows it in the panel. `end` returns what went wrong, if anything.
fn start<T: Send + 'static, F: Future<Output = Result<T>> + Send + 'static>(
    title: String,
    work: impl FnOnce(Arc<dyn Observer>, CancellationToken) -> F,
    window: &mut Window,
    cx: &mut App,
    end: impl FnOnce(Result<T>, &mut Window, &mut App) -> Option<String> + 'static,
) {
    let progress = Arc::new(Mutex::new(Progress::default()));
    let cancel = CancellationToken::new();
    let (ask, mut asks) = mpsc::unbounded();
    let bridge = Bridge {
        progress: progress.clone(),
        ask,
        always: Mutex::default(),
    };
    let job = runtime::run(cx, work(Arc::new(bridge), cancel.clone()));
    let hub = hub(cx);
    let id = hub.update(cx, |t, cx| {
        t.next += 1;
        let (id, title, cancel) = (t.next, title.into(), cancel.clone());
        let started = Instant::now();
        t.list.push(Transfer {
            id,
            title,
            progress,
            cancel,
            started,
            problem: None,
        });
        cx.notify();
        id
    });
    window
        .spawn(cx, async move |cx| {
            let mut job = Box::pin(job.fuse());
            let result = loop {
                let mut tick = cx
                    .background_executor()
                    .timer(Duration::from_millis(150))
                    .fuse();
                futures::select_biased! {
                    ask = asks.select_next_some() => {
                        let answer = cx.update(|window, cx| {
                            dialogs::conflict(&ask.name, ask.folder, window, cx)
                        });
                        // A closed dialog drops its sender, which means cancel.
                        let answer = match answer {
                            Ok(answer) => answer.await.ok().flatten(),
                            Err(_) => None,
                        };
                        let _ = ask.reply.send(answer);
                    }
                    result = job => break result,
                    _ = tick => hub.update(cx, |_, cx| cx.notify()),
                }
            };
            let _ = cx.update(|window, cx| {
                let problem = end(result, window, cx).filter(|_| !cancel.is_cancelled());
                hub.update(cx, |t, cx| {
                    match (problem, t.list.iter().position(|t| t.id == id)) {
                        (Some(problem), Some(i)) => t.list[i].problem = Some(problem.into()),
                        (None, Some(i)) => drop(t.list.remove(i)),
                        _ => {}
                    }
                    cx.notify();
                });
            });
        })
        .detach();
}

/// A short message that goes away by itself.
pub fn toast(text: impl Into<SharedString>, window: &mut Window, cx: &mut App) {
    window.push_notification(Notification::info(text), cx);
}

pub fn toast_error(error: &anyhow::Error, window: &mut Window, cx: &mut App) {
    window.push_notification(
        Notification::error(format!("{error:#}")).autohide(false),
        cx,
    );
}

impl Transfers {
    pub fn new() -> Self {
        Self {
            list: Vec::new(),
            next: 0,
        }
    }

    /// How many are still running.
    pub fn running(&self) -> usize {
        self.list.iter().filter(|t| t.problem.is_none()).count()
    }

    fn row(&self, t: &Transfer, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let id = t.id;
        let Progress { name, done, total } = t.progress.lock().unwrap().clone();
        let part = total.map(|t| match t.bytes {
            0 => done.files as f32 / t.files.max(1) as f32,
            bytes => done.bytes as f32 / bytes as f32,
        });
        let speed = done.bytes as f64 / t.started.elapsed().as_secs_f64().max(0.5);
        let status = match (&t.problem, total) {
            (Some(problem), _) => problem.to_string(),
            (None, Some(total)) if total.bytes >= done.bytes => format!(
                "{} of {} · {}/s",
                human_size(done.bytes),
                human_size(total.bytes),
                human_size(speed as u64)
            ),
            _ => format!(
                "{} · {}/s",
                human_size(done.bytes),
                human_size(speed as u64)
            ),
        };
        let failed = t.problem.is_some();
        let (what, tip) = if failed {
            ("x", "Dismiss")
        } else {
            ("circle-x", "Cancel")
        };
        div()
            .flex()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                icon(if failed { "triangle-alert" } else { "copy" })
                                    .text_color(if failed { p.danger } else { p.accent }),
                            )
                            .child(div().truncate().child(t.title.clone())),
                    )
                    .when(!failed, |b| {
                        b.child(div().text_xs().text_color(p.muted).truncate().child(name))
                            .child(
                                div().my_1().h(px(4.)).rounded_full().bg(p.sunken).child(
                                    div()
                                        .h_full()
                                        .rounded_full()
                                        .bg(p.accent)
                                        .w(relative(part.unwrap_or(0.).clamp(0., 1.))),
                                ),
                            )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(if failed { p.danger } else { p.faint })
                            .child(status),
                    ),
            )
            .child(
                icon_button(("transfer", id), what, tip, true, cx).on_click(cx.listener(
                    move |this, _, _, cx| {
                        let Some(i) = this.list.iter().position(|t| t.id == id) else {
                            return;
                        };
                        if this.list[i].problem.is_some() {
                            this.list.remove(i);
                        } else {
                            this.list[i].cancel.cancel();
                        }
                        cx.notify();
                    },
                )),
            )
    }
}

impl Render for Transfers {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors().clone();
        // Those done in a blink would only flicker.
        let shown: Vec<_> = self
            .list
            .iter()
            .filter(|t| t.problem.is_some() || t.started.elapsed() > Duration::from_millis(400))
            .map(|t| self.row(t, cx).into_any_element())
            .collect();
        div()
            .absolute()
            .right_4()
            .bottom_4()
            .when(!shown.is_empty(), |b| {
                b.child(
                    div()
                        .id("transfers")
                        .occlude()
                        .w(px(340.))
                        .max_h(px(360.))
                        .overflow_y_scroll()
                        .py_1()
                        .rounded(px(14.))
                        .border_1()
                        .border_color(p.line_strong)
                        .bg(p.float)
                        .shadow_lg()
                        .children(shown),
                )
            })
    }
}
