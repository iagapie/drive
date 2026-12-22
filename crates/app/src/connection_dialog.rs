//! The dialog that adds or edits a connection. Its fields come from the provider, so a new
//! provider needs nothing here.

use std::{collections::HashMap, sync::Arc};

use drive_core::{
    profile::{Profile, TUNNEL, TUNNEL_ENABLED},
    provider::{Field, FieldKind},
    providers,
    watched::Watched,
};
use gpui::{
    AnyElement, App, Context, Entity, Focusable, IntoElement, Render, SharedString, Task, Window,
    div, prelude::*, px,
};
use gpui_component::{
    IndexPath, WindowExt,
    input::{Input, InputState},
    scroll::ScrollableElement,
    select::{Select, SelectItem, SelectState},
    switch::Switch,
};

use crate::{
    connect, dialogs,
    theme::Colors,
    ui::{Look, button, icon},
    workspace::{Workspace, color},
};

const COLORS: [&str; 8] = [
    "#10b981", "#3b82f6", "#8b5cf6", "#ec4899", "#ef4444", "#f59e0b", "#84cc16", "#71717a",
];

#[derive(Clone, PartialEq)]
struct Choice {
    value: &'static str,
    label: &'static str,
}

impl SelectItem for Choice {
    type Value = &'static str;
    fn title(&self) -> SharedString {
        self.label.into()
    }
    fn value(&self) -> &Self::Value {
        &self.value
    }
}

enum Widget {
    Input(Entity<InputState>),
    Select(Entity<SelectState<Vec<Choice>>>),
    /// Switches and tokens keep their value in the profile.
    Value,
}

enum Outcome {
    Working,
    Good(SharedString),
    Bad(SharedString),
}

struct Form {
    workspace: Entity<Workspace>,
    profile: Profile,
    name: Entity<InputState>,
    widgets: HashMap<String, Widget>,
    tunnel: bool,
    outcome: Option<Outcome>,
    job: Option<Task<()>>,
}

pub fn open(workspace: Entity<Workspace>, mut profile: Profile, window: &mut Window, cx: &mut App) {
    let new = profile.id.is_empty();
    if profile.provider.is_empty() {
        profile.provider = providers::ALL[0].id.into();
        profile.color = COLORS[rand_index()].into();
    }
    let form = cx.new(|cx| Form::new(workspace, profile, window, cx));
    let first = std::cell::Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first.replace(false) {
            form.read(cx).name.focus_handle(cx).focus(window, cx);
        }
        let buttons = form.update(cx, |form, cx| form.buttons(cx));
        let title = if new {
            "New connection"
        } else {
            "Edit connection"
        };
        let enter = form.clone();
        // A click next to it must not throw away what was typed.
        dialogs::frame(dialog, title, 720., form.clone(), buttons, cx)
            .overlay_closable(false)
            .on_ok(move |_, window, cx| {
                enter.update(cx, |form, cx| form.save_and_connect(window, cx));
                false
            })
    });
}

/// Which color a new connection starts with.
fn rand_index() -> usize {
    jiff::Timestamp::now().as_millisecond() as usize % COLORS.len()
}

impl Form {
    fn new(
        workspace: Entity<Workspace>,
        profile: Profile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("My connection")
                .default_value(profile.name.clone())
        });
        let mut this = Self {
            workspace,
            profile,
            name,
            widgets: HashMap::new(),
            tunnel: false,
            outcome: None,
            job: None,
        };
        this.build(window, cx);
        this
    }

    /// Makes the widgets of the provider's fields, from the values of the profile.
    fn build(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.profile.fill_defaults();
        self.widgets.clear();
        for (key, field) in self.profile.fields() {
            let value = self.profile.values.raw(&key).to_string();
            let widget = match field.kind {
                FieldKind::Text | FieldKind::Secret | FieldKind::File => {
                    Widget::Input(cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(field.placeholder)
                            .masked(field.kind == FieldKind::Secret)
                            .default_value(value)
                    }))
                }
                FieldKind::Select(options) => {
                    let at = options.iter().position(|(v, _)| *v == value).unwrap_or(0);
                    let items: Vec<_> = options
                        .iter()
                        .map(|&(value, label)| Choice { value, label })
                        .collect();
                    let state = cx.new(|cx| {
                        SelectState::new(items, Some(IndexPath::default().row(at)), window, cx)
                    });
                    // Other fields may depend on it.
                    cx.observe(&state, |this, _, cx| {
                        this.read(cx);
                        cx.notify();
                    })
                    .detach();
                    Widget::Select(state)
                }
                FieldKind::Switch | FieldKind::Token => Widget::Value,
            };
            self.widgets.insert(key, widget);
        }
    }

    /// Takes what was typed into the profile.
    fn read(&mut self, cx: &App) {
        for (key, widget) in &self.widgets {
            match widget {
                Widget::Input(input) => self
                    .profile
                    .values
                    .set(key, input.read(cx).value().to_string()),
                Widget::Select(select) => {
                    if let Some(value) = select.read(cx).selected_value() {
                        self.profile.values.set(key, *value)
                    }
                }
                Widget::Value => {}
            }
        }
        self.profile.name = self.name.read(cx).value().trim().to_string();
        if self.profile.name.is_empty() {
            let host = self.profile.values.get("host");
            let label = self.profile.info().map_or("", |i| i.label);
            self.profile.name = if host.is_empty() { label } else { host }.to_string();
        }
    }

    fn set_provider(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        // Fields with the same key (host, user…) keep their value.
        self.read(cx);
        if self.name.read(cx).value().is_empty() {
            self.profile.name.clear();
        }
        self.profile.provider = id.into();
        self.outcome = None;
        self.build(window, cx);
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) -> anyhow::Result<Profile> {
        self.read(cx);
        self.profile.validate()?;
        // A provider's settings only: others stay behind when the type changes.
        let fields = self.profile.fields();
        self.profile
            .values
            .0
            .retain(|k, _| k == TUNNEL_ENABLED || fields.iter().any(|(f, _)| f == k));
        let saved = connect::store(cx).save(self.profile.clone())?;
        self.profile.id = saved.id.clone();
        Ok(saved)
    }

    /// Tries the settings. With `then`, a connection that works is passed on.
    fn attempt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Arc<Watched>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.read(cx);
        if let Err(e) = self.profile.validate() {
            self.outcome = Some(Outcome::Bad(format!("{e:#}").into()));
            return cx.notify();
        }
        self.outcome = Some(Outcome::Working);
        // The unsaved settings are tried, without touching the saved ones.
        let id = std::mem::take(&mut self.profile.id);
        let work = connect::connect(self.profile.clone(), window, cx);
        self.profile.id = id;
        self.job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok((learnt, provider)) => {
                        this.profile.values = learnt.values;
                        this.build(window, cx);
                        this.outcome = Some(Outcome::Good("Connected".into()));
                        then(this, provider, window, cx);
                    }
                    Err(e) => this.outcome = Some(Outcome::Bad(format!("{e:#}").into())),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Saves and closes the dialog.
    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.save(cx) {
            Ok(_) => {
                self.workspace.update(cx, |w, cx| w.reload_profiles(cx));
                window.close_dialog(cx);
                true
            }
            Err(e) => {
                self.outcome = Some(Outcome::Bad(format!("{e:#}").into()));
                cx.notify();
                false
            }
        }
    }

    fn save_and_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.attempt(window, cx, |this, provider, window, cx| {
            if this.finish(window, cx) {
                let id = this.profile.id.clone();
                this.workspace
                    .update(cx, |w, cx| w.connected(id, provider, window, cx));
            }
        })
    }

    fn buttons(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        vec![
            button("test", "Test connection", Look::Plain, cx)
                .on_click(
                    cx.listener(|this, _, window, cx| this.attempt(window, cx, |_, _, _, _| {})),
                )
                .into_any_element(),
            div().flex_1().into_any_element(),
            button("cancel", "Cancel", Look::Plain, cx)
                .on_click(|_, window, cx| window.close_dialog(cx))
                .into_any_element(),
            button("save", "Save", Look::Plain, cx)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.finish(window, cx);
                }))
                .into_any_element(),
            button("connect", "Save & connect", Look::Primary, cx)
                .on_click(cx.listener(|this, _, window, cx| this.save_and_connect(window, cx)))
                .into_any_element(),
        ]
    }

    fn field(&self, key: &str, field: &Field, cx: &mut Context<Self>) -> AnyElement {
        let p = cx.colors().clone();
        let id = SharedString::from(key.to_string());
        let control = match (&self.widgets[key], field.kind) {
            (Widget::Input(input), FieldKind::Secret) => {
                Input::new(input).mask_toggle().into_any_element()
            }
            (Widget::Input(input), FieldKind::File) => div()
                .flex()
                .gap_2()
                .child(div().flex_1().child(Input::new(input)))
                .child(button(id, "Choose…", Look::Plain, cx).on_click({
                    let input = input.clone();
                    cx.listener(move |_, _, window, cx| pick(input.clone(), window, cx))
                }))
                .into_any_element(),
            (Widget::Input(input), _) => Input::new(input).into_any_element(),
            (Widget::Select(select), _) => Select::new(select).into_any_element(),
            (Widget::Value, FieldKind::Token) => {
                let signed_in = !self.profile.values.get(key).is_empty();
                let key = key.to_string();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(30.))
                    .text_color(p.muted)
                    .child(if signed_in {
                        "Signed in"
                    } else {
                        "Your browser opens to sign in when you connect"
                    })
                    .when(signed_in, |b| {
                        b.child(
                            button(id, "Sign out", Look::Plain, cx).on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.profile.values.set(&key, "");
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .into_any_element()
            }
            (Widget::Value, _) => {
                return div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(self.switch(key, field.label, cx))
                    .when(!field.hint.is_empty(), |b| {
                        b.child(
                            div()
                                .text_size(px(11.))
                                .text_color(p.faint)
                                .child(field.hint),
                        )
                    })
                    .into_any_element();
            }
        };
        self.labeled(field.label, field.required, field.hint, control, cx)
    }

    fn labeled(
        &self,
        label: &'static str,
        required: bool,
        hint: &'static str,
        control: impl IntoElement,
        cx: &App,
    ) -> AnyElement {
        let p = cx.colors();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .gap_1()
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .child(label)
                    .when(required, |b| b.child(div().text_color(p.danger).child("*"))),
            )
            .child(control)
            .when(!hint.is_empty(), |b| {
                b.child(div().text_size(px(11.)).text_color(p.faint).child(hint))
            })
            .into_any_element()
    }

    fn switch(
        &self,
        key: &str,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let on = self.profile.values.is_on(key);
        let id = SharedString::from(format!("switch-{key}"));
        let key = key.to_string();
        Switch::new(id)
            .label(label)
            .checked(on)
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                this.profile.values.set(&key, if *on { "true" } else { "" });
                cx.notify();
            }))
    }

    fn section(
        &self,
        tunnel: bool,
        label: &'static str,
        image: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let on = self.tunnel == tunnel;
        let used = tunnel && self.profile.values.is_on(TUNNEL_ENABLED);
        div()
            .id(label)
            .flex()
            .items_center()
            .gap_2()
            .h(px(30.))
            .px_2()
            .rounded(px(8.))
            .border_1()
            .border_color(if on {
                p.line_strong
            } else {
                gpui::transparent_black()
            })
            .when(on, |b| b.bg(p.raised))
            .when(!on, |b| b.hover(|s| s.bg(p.hover)))
            .text_color(if on { p.fg } else { p.muted })
            .child(icon(image).text_color(if on { p.accent } else { p.muted }))
            .child(div().flex_1().child(label))
            .when(used, |b| {
                b.child(div().size(px(6.)).rounded_full().bg(p.ok))
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.tunnel = tunnel;
                cx.notify();
            }))
    }
}

/// Lets the user pick a file, for a field that holds its path.
fn pick(input: Entity<InputState>, window: &mut Window, cx: &mut Context<Form>) {
    let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: None,
    });
    cx.spawn_in(window, async move |_, cx| {
        if let Ok(Ok(Some(paths))) = picked.await {
            let path = paths[0].to_string_lossy().into_owned();
            let _ = cx.update(|window, cx| {
                input.update(cx, |input, cx| input.set_value(path, window, cx))
            });
        }
    })
    .detach();
}

impl Render for Form {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors().clone();
        let mut rows: Vec<AnyElement> = Vec::new();
        if self.tunnel {
            rows.push(
                self.switch(TUNNEL_ENABLED, "Connect through an SSH server", cx)
                    .into_any_element(),
            );
            if !self.profile.values.is_on(TUNNEL_ENABLED) {
                let text = "Use it for servers that can only be reached from another one. Host \
                            names are then looked up there.";
                rows.push(div().text_color(p.muted).child(text).into_any_element());
            }
        } else {
            let kinds = providers::ALL.iter().map(|info| {
                let on = info.id == self.profile.provider;
                let id = info.id;
                div()
                    .id(id)
                    .flex()
                    .flex_1()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .py_2()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(if on { p.accent } else { p.line })
                    .bg(if on { p.accent_soft } else { p.sunken })
                    .when(!on, |b| b.hover(|s| s.bg(p.hover)))
                    .text_size(px(12.))
                    .text_color(if on { p.fg } else { p.muted })
                    .child(icon(info.icon).size(px(18.)).text_color(if on {
                        p.accent
                    } else {
                        p.muted
                    }))
                    .child(info.label)
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.set_provider(id, window, cx)),
                    )
            });
            rows.push(
                div()
                    .flex()
                    .gap_2()
                    .children(kinds.collect::<Vec<_>>())
                    .into_any_element(),
            );
            let colors = COLORS.iter().map(|hex| {
                let on = self.profile.color == *hex;
                div()
                    .id(*hex)
                    .size(px(18.))
                    .rounded_full()
                    .bg(color(hex).unwrap_or(p.accent))
                    .border_2()
                    .border_color(if on { p.fg } else { gpui::transparent_black() })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.profile.color = hex.to_string();
                        cx.notify();
                    }))
            });
            let colors = div()
                .flex()
                .items_center()
                .gap_1()
                .h(px(30.))
                .children(colors.collect::<Vec<_>>());
            rows.push(
                div()
                    .flex()
                    .gap_4()
                    .child(div().flex_1().child(self.labeled(
                        "Name",
                        false,
                        "",
                        Input::new(&self.name),
                        cx,
                    )))
                    .child(self.labeled("Color", false, "", colors, cx))
                    .into_any_element(),
            );
            let note = self.profile.info().map_or("", |i| i.note);
            if !note.is_empty() {
                rows.push(div().text_color(p.muted).child(note).into_any_element());
            }
        }
        for (key, field) in self.profile.fields() {
            if key.starts_with(TUNNEL) == self.tunnel && self.profile.applies(&key, &field) {
                rows.push(self.field(&key, &field, cx));
            }
        }
        let outcome = self.outcome.as_ref().map(|o| {
            let (image, text, color): (_, SharedString, _) = match o {
                Outcome::Working => ("loader-circle", "Connecting…".into(), p.muted),
                Outcome::Good(text) => ("circle-check", text.clone(), p.ok),
                Outcome::Bad(text) => ("triangle-alert", text.clone(), p.danger),
            };
            div()
                .flex()
                .items_start()
                .gap_2()
                .px_4()
                .py_2()
                .border_t_1()
                .border_color(p.line)
                .text_color(color)
                .child(icon(image).mt_0p5().text_color(color))
                .child(div().flex_1().min_w_0().child(text))
        });
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .h(px(440.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_none()
                            .gap_1()
                            .w(px(176.))
                            .p_2()
                            .border_r_1()
                            .border_color(p.line)
                            .bg(p.sunken)
                            .child(self.section(false, "Connection", "plug", cx))
                            .child(self.section(true, "SSH tunnel", "waypoints", cx)),
                    )
                    .child(
                        div().flex_1().min_w_0().h_full().child(
                            div()
                                .id(if self.tunnel { "tunnel" } else { "own" })
                                .size_full()
                                .overflow_y_scrollbar()
                                .child(div().flex().flex_col().gap_3().p_4().children(rows)),
                        ),
                    ),
            )
            .children(outcome)
    }
}
