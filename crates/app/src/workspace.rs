//! The window: connections on the left, tabs on the right.

use std::{collections::HashMap, sync::Arc, time::Duration};

use drive_core::{Entry, Provider, profile::Profile, providers::local, watched::Watched};
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, Global, IntoElement, MouseButton,
    ObjectFit, Render, SharedString, Subscription, Task, Window, actions, div, img, prelude::*, px,
};
use gpui_component::{
    Icon, WindowExt,
    input::{Input, InputState},
    menu::{ContextMenuExt, PopupMenuItem},
    scroll::ScrollableElement,
};

use crate::{
    browser::{self, Browser, BrowserEvent, Dragged, Source},
    connect, connection_dialog, dialogs,
    logs::Logs,
    runtime,
    settings::{Appearance, Settings},
    terminal::Terminal,
    theme::{self, Colors},
    transfers::{Transfers, hub, toast_error},
    ui::{self, Look, icon, icon_button},
};

actions!(
    drive,
    [
        NewTab,
        CloseTab,
        NextTab,
        PreviousTab,
        NewConnection,
        ToggleSidebar,
        ToggleLogs,
        Quit
    ]
);

/// The source id of this computer.
pub const LOCAL: &str = "local";

/// The one provider of this computer: copies between its tabs must see the same one.
pub struct LocalDisk(pub Arc<dyn Provider>);
impl Global for LocalDisk {}

pub fn local(cx: &App) -> Arc<dyn Provider> {
    cx.global::<LocalDisk>().0.clone()
}

enum Connection {
    Connecting,
    Open {
        provider: Arc<Watched>,
        /// Why it stopped working.
        lost: Option<SharedString>,
        again: bool,
        _watch: Task<()>,
    },
    Failed(SharedString),
}

enum Content {
    Files(Entity<Browser>),
    Terminal(Entity<Terminal>),
}

struct Tab {
    source: Source,
    content: Content,
    _events: Option<Subscription>,
}

pub struct Workspace {
    profiles: Vec<Profile>,
    connections: HashMap<String, Connection>,
    places: Vec<(&'static str, &'static str, Vec<Entry>)>,
    tabs: Vec<Tab>,
    active: usize,
    filter: Entity<InputState>,
    transfers: Entity<Transfers>,
    logs: Option<Entity<Logs>>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

/// `#rrggbb` as a color.
pub fn color(hex: &str) -> Option<gpui::Hsla> {
    gpui::Rgba::try_from(hex).ok().map(Into::into)
}

fn source(profile: &Profile) -> Source {
    Source {
        id: profile.id.clone(),
        name: profile.name.clone().into(),
        icon: profile.info().map_or("server", |i| i.icon),
        color: color(&profile.color),
    }
}

fn local_source() -> Source {
    Source {
        id: LOCAL.into(),
        name: "This computer".into(),
        icon: "monitor",
        color: None,
    }
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter connections"));
        let transfers = hub(cx);
        let mut places = Vec::new();
        for (name, icon, path) in [
            ("Home", "house", dirs::home_dir()),
            ("Desktop", "app-window", dirs::desktop_dir()),
            ("Documents", "file-text", dirs::document_dir()),
            ("Downloads", "download", dirs::download_dir()),
        ] {
            if let Some(path) = path.filter(|p| p.is_dir()) {
                places.push((name, icon, local::trail(&path)));
            }
        }
        let root = places
            .first()
            .and_then(|(_, _, trail)| trail.first().cloned());
        places.push(("Computer", "hard-drive", root.into_iter().collect()));
        let subscriptions = vec![
            cx.observe(&transfers, |_, _, cx| cx.notify()),
            cx.observe(&filter, |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |_, _, cx| theme::apply(cx)),
        ];
        let mut this = Self {
            profiles: connect::store(cx).list(),
            connections: HashMap::new(),
            places,
            tabs: vec![],
            active: 0,
            filter,
            transfers,
            logs: None,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this.go_to_place(0, window, cx);
        this
    }

    pub fn reload_profiles(&mut self, cx: &mut Context<Self>) {
        self.profiles = connect::store(cx).list();
        for tab in &mut self.tabs {
            if let Some(profile) = self.profiles.iter().find(|p| p.id == tab.source.id) {
                tab.source = source(profile);
            }
        }
        cx.notify();
    }

    // Tabs.

    fn open_files(
        &mut self,
        source: Source,
        provider: Arc<dyn Provider>,
        path: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let browser = cx.new(|cx| Browser::new(source.clone(), provider, path, window, cx));
        let events = cx.subscribe_in(&browser, window, |this, browser, event, window, cx| {
            let b = browser.read(cx);
            let (source, provider) = (b.source.clone(), b.provider.clone());
            match event {
                BrowserEvent::Moved => cx.notify(),
                BrowserEvent::OpenTab(trail) => {
                    this.open_files(source, provider, trail.clone(), window, cx)
                }
                BrowserEvent::OpenTerminal => this.open_terminal(source, provider, window, cx),
            }
        });
        self.add(
            Tab {
                source,
                content: Content::Files(browser),
                _events: Some(events),
            },
            window,
            cx,
        );
    }

    fn open_terminal(
        &mut self,
        source: Source,
        provider: Arc<dyn Provider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal = cx.new(|cx| Terminal::new(provider, window, cx));
        self.add(
            Tab {
                source,
                content: Content::Terminal(terminal),
                _events: None,
            },
            window,
            cx,
        );
    }

    fn add(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        let at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(at, tab);
        self.activate(at, window, cx);
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = index;
        let handle = match self.tabs.get(index).map(|t| &t.content) {
            Some(Content::Files(b)) => b.focus_handle(cx),
            Some(Content::Terminal(t)) => t.focus_handle(cx),
            None => self.focus.clone(),
        };
        window.focus(&handle, cx);
        cx.notify();
    }

    fn close(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs.remove(index);
        let active = self.active;
        let next = if index < active { active - 1 } else { active };
        self.activate(next.min(self.tabs.len().saturating_sub(1)), window, cx);
    }

    fn cycle(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.is_empty() {
            let next = (self.active as isize + by).rem_euclid(self.tabs.len() as isize);
            self.activate(next as usize, window, cx);
        }
    }

    /// Another tab of the same connection, at its starting folder.
    fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.get(self.active).map(|t| t.source.id.clone()) {
            Some(id) if id != LOCAL => self.open_connection(&id, true, window, cx),
            _ => {
                let path = self.places[0].2.clone();
                self.open_files(local_source(), local(cx), path, window, cx);
            }
        }
    }

    /// The files tab of a source, preferring the one in front.
    fn tab_of(&self, id: &str) -> Option<usize> {
        let fits = |t: &Tab| t.source.id == id && matches!(t.content, Content::Files(_));
        if self.tabs.get(self.active).is_some_and(fits) {
            return Some(self.active);
        }
        self.tabs.iter().position(fits)
    }

    fn go_to_place(&mut self, place: usize, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.places[place].2.clone();
        match self.tab_of(LOCAL) {
            Some(i) => {
                if let Content::Files(b) = &self.tabs[i].content {
                    b.update(cx, |b, cx| b.go(path, cx));
                }
                self.activate(i, window, cx);
            }
            None => self.open_files(local_source(), local(cx), path, window, cx),
        }
    }

    // Connections.

    /// Shows a connection, connecting first when needed.
    fn open_connection(
        &mut self,
        id: &str,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !new_tab && let Some(i) = self.tab_of(id) {
            return self.activate(i, window, cx);
        }
        let id = id.to_string();
        if let Some(Connection::Open { provider, .. }) = self.connections.get(&id) {
            return self.start(id, provider.clone(), window, cx);
        }
        if matches!(self.connections.get(&id), Some(Connection::Connecting)) {
            return;
        }
        self.connections.insert(id.clone(), Connection::Connecting);
        cx.notify();
        let profile = connect::load(&id, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let profile = profile.await?;
                cx.update(|window, cx| connect::connect(profile, window, cx))?
                    .await
            };
            let result = result.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((_, provider)) => this.connected(id, provider, window, cx),
                Err(e) => {
                    this.connections
                        .insert(id, Connection::Failed(format!("{e:#}").into()));
                    toast_error(&e, window, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn connected(
        &mut self,
        id: String,
        provider: Arc<Watched>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _watch = self.watch(id.clone(), provider.clone(), cx);
        let connection = Connection::Open {
            provider: provider.clone(),
            lost: None,
            again: false,
            _watch,
        };
        self.connections.insert(id.clone(), connection);
        self.start(id, provider, window, cx);
    }

    /// Notices when a connection is lost, also while nothing uses it.
    fn watch(&self, id: String, provider: Arc<Watched>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let p = provider.clone();
                let ask = this.update(cx, |_, cx| {
                    runtime::run(
                        cx,
                        async move { Ok(p.lost().await.map(SharedString::from)) },
                    )
                });
                let Ok(ask) = ask else { return };
                let Ok(now) = ask.await else { return };
                let done = this.update(cx, |this, cx| {
                    if let Some(Connection::Open { lost, .. }) = this.connections.get_mut(&id)
                        && *lost != now
                    {
                        *lost = now;
                        cx.notify();
                    }
                });
                if done.is_err() {
                    return;
                }
            }
        })
    }

    fn reconnect(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Connection::Open {
            provider, again, ..
        }) = self.connections.get_mut(id)
        else {
            return;
        };
        if std::mem::replace(again, true) {
            return;
        }
        let (id, provider) = (id.to_string(), provider.clone());
        let job = runtime::run(cx, async move { provider.reconnect().await });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(Connection::Open { lost, again, .. }) = this.connections.get_mut(&id) {
                    *again = false;
                    *lost = result.as_ref().err().map(|e| format!("{e:#}").into());
                }
                match result {
                    Ok(()) => {
                        for tab in this.tabs.iter().filter(|t| t.source.id == id) {
                            if let Content::Files(b) = &tab.content {
                                b.update(cx, |b, cx| b.refresh(cx));
                            }
                        }
                    }
                    Err(e) => toast_error(&e, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Opens a tab where the connection starts.
    fn start(
        &mut self,
        id: String,
        provider: Arc<dyn Provider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.profiles.iter().find(|p| p.id == id).map(source) else {
            return;
        };
        let p = provider.clone();
        let start = crate::runtime::run(cx, async move { p.start().await });
        cx.spawn_in(window, async move |this, cx| {
            let result = start.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(path) => this.open_files(source, provider, path, window, cx),
                Err(e) => toast_error(&e, window, cx),
            });
        })
        .detach();
        cx.notify();
    }

    fn shell(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.profiles.iter().find(|p| p.id == id).map(source);
        if let (Some(Connection::Open { provider, .. }), Some(source)) =
            (self.connections.get(id), source)
        {
            self.open_terminal(source, provider.clone(), window, cx);
        }
    }

    pub fn disconnect(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.connections.remove(id);
        self.tabs.retain(|t| t.source.id != id);
        self.activate(
            self.active.min(self.tabs.len().saturating_sub(1)),
            window,
            cx,
        );
    }

    fn edit(&mut self, id: Option<&str>, copy: bool, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        let Some(id) = id else {
            return connection_dialog::open(this, Profile::default(), window, cx);
        };
        let profile = connect::load(id, cx);
        cx.spawn_in(window, async move |_, cx| {
            let profile = profile.await;
            let _ = cx.update(|window, cx| match profile {
                Ok(mut profile) => {
                    if copy {
                        profile.id.clear();
                        profile.name += " copy";
                    }
                    connection_dialog::open(this, profile, window, cx)
                }
                Err(e) => toast_error(&e, window, cx),
            });
        })
        .detach();
    }

    fn delete(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.iter().find(|p| p.id == id) else {
            return;
        };
        let answer = dialogs::confirm(
            format!("Delete the connection “{}”?", profile.name),
            "Its settings and passwords are removed from this computer. The files stay where \
             they are.",
            "Delete",
            Look::Danger,
            window,
            cx,
        );
        let id = id.to_string();
        cx.spawn_in(window, async move |this, cx| {
            if answer.await.is_err() {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.disconnect(&id, window, cx);
                if let Err(e) = connect::store(cx).delete(&id) {
                    toast_error(&e, window, cx);
                }
                this.reload_profiles(cx);
            });
        })
        .detach();
    }

    // Drawing.

    fn heading(text: &'static str, cx: &App) -> impl IntoElement + use<> {
        div()
            .px_3()
            .pt_3()
            .pb_1()
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(cx.colors().faint)
            .child(text)
    }

    /// A line of the sidebar; `on` raises it like Quire's selected table.
    fn line(id: impl Into<gpui::ElementId>, on: bool, cx: &App) -> gpui::Stateful<gpui::Div> {
        let p = cx.colors();
        let hover = p.hover;
        div()
            .id(id)
            .flex()
            .items_center()
            .gap_2()
            .h(px(28.))
            .mx_1p5()
            .px_2()
            .rounded(px(8.))
            .border_1()
            .border_color(if on {
                p.line_strong
            } else {
                gpui::transparent_black()
            })
            .when(on, |b| b.bg(p.raised).shadow_xs())
            .when(!on, |b| b.hover(move |s| s.bg(hover)))
    }

    fn connection_line(
        &self,
        profile: &Profile,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let id = profile.id.clone();
        let active = self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.source.id == id);
        let state = self.connections.get(&id);
        let (dot, tip) = match state {
            None => (None, SharedString::default()),
            Some(Connection::Connecting | Connection::Open { again: true, .. }) => {
                (Some(p.warn), "Connecting…".into())
            }
            Some(Connection::Open {
                lost: Some(why), ..
            }) => (Some(p.danger), why.clone()),
            Some(Connection::Open { .. }) => (Some(p.ok), "Connected".into()),
            Some(Connection::Failed(why)) => (Some(p.danger), why.clone()),
        };
        let open = matches!(state, Some(Connection::Open { .. }));
        let shell =
            matches!(state, Some(Connection::Open { provider, .. }) if provider.has_shell());
        let source = source(profile);
        let this = cx.entity();
        Self::line(SharedString::from(id.clone()), active, cx)
            .child(
                div()
                    .w(px(3.))
                    .h(px(14.))
                    .rounded_full()
                    .bg(source.color.unwrap_or(p.line_strong)),
            )
            .child(icon(source.icon).text_color(if active { p.fg } else { p.muted }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(if active || open { p.fg } else { p.muted })
                    .child(source.name),
            )
            .children(dot.map(|color| {
                div()
                    .id("state")
                    .size(px(7.))
                    .rounded_full()
                    .bg(color)
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
            }))
            .on_click({
                let id = id.clone();
                cx.listener(move |this, _, window, cx| this.open_connection(&id, false, window, cx))
            })
            .context_menu(move |menu, _, _| {
                let item = |label: &'static str,
                            image: &str,
                            run: fn(&mut Self, &str, &mut Window, &mut Context<Self>)| {
                    let (this, id) = (this.clone(), id.clone());
                    PopupMenuItem::new(label)
                        .icon(Icon::empty().path(format!("icons/{image}.svg")))
                        .on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| run(this, &id, window, cx))
                        })
                };
                let mut menu = menu
                    .item(item("Open", "folder-open", |t, id, w, cx| {
                        t.open_connection(id, false, w, cx)
                    }))
                    .item(item("Open in new tab", "panel-top", |t, id, w, cx| {
                        t.open_connection(id, true, w, cx)
                    }));
                if shell {
                    menu = menu.item(item("Open terminal", "terminal", Self::shell));
                }
                if open {
                    menu = menu.item(item("Disconnect", "unplug", Self::disconnect));
                }
                menu.separator()
                    .item(item("Edit", "pencil", |t, id, w, cx| {
                        t.edit(Some(id), false, w, cx)
                    }))
                    .item(item("Duplicate", "copy", |t, id, w, cx| {
                        t.edit(Some(id), true, w, cx)
                    }))
                    .separator()
                    .item(item("Delete", "trash", Self::delete).danger())
            })
    }

    fn sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let settings = cx.global::<Settings>().clone();
        let filter = self.filter.read(cx).value().to_lowercase();
        let place = match self.tabs.get(self.active) {
            Some(Tab {
                source,
                content: Content::Files(b),
                ..
            }) if source.id == LOCAL => {
                let at = b.read(cx).current();
                self.places
                    .iter()
                    .position(|(_, _, t)| t.last().is_some_and(|e| e.id == at))
            }
            _ => None,
        };
        let places: Vec<_> = self
            .places
            .iter()
            .enumerate()
            .filter(|(_, (name, ..))| name.to_lowercase().contains(&filter))
            .map(|(i, (name, image, _))| {
                let on = place == Some(i);
                Self::line(("place", i), on, cx)
                    .child(icon(image).text_color(if on { p.accent } else { p.muted }))
                    .child(
                        div()
                            .text_color(if on { p.fg } else { p.muted })
                            .child(*name),
                    )
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.go_to_place(i, window, cx)),
                    )
            })
            .collect();
        let shown: Vec<_> = self
            .profiles
            .iter()
            .filter(|p| p.name.to_lowercase().contains(&filter))
            .cloned()
            .collect();
        let connections: Vec<_> = shown
            .iter()
            .map(|p| self.connection_line(p, cx).into_any_element())
            .collect();
        let none = self.profiles.is_empty();
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(settings.sidebar))
            .h_full()
            .bg(p.panel)
            .border_r_1()
            .border_color(p.line)
            .child(
                drag_window(div().id("sidebar-top"))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_end()
                    .h(px(44.))
                    .px_2()
                    .child(
                        icon_button("hide", "panel-left-close", "Hide sidebar", true, cx)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                    )
                    .child(
                        icon_button("add", "plus", "New connection", true, cx).on_click(
                            cx.listener(|this, _, window, cx| this.edit(None, false, window, cx)),
                        ),
                    ),
            )
            .child(
                div().px_2().pb_1().child(
                    Input::new(&self.filter)
                        .cleanable(true)
                        .prefix(icon("search").size(px(13.)).text_color(p.faint)),
                ),
            )
            .child(
                div()
                    .id("sources")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(Self::heading("This computer", cx))
                    .children(places)
                    .child(Self::heading("Connections", cx))
                    .children(connections)
                    .when(none, |b| {
                        b.child(
                            div()
                                .px_3()
                                .py_2()
                                .flex()
                                .flex_col()
                                .items_start()
                                .gap_2()
                                .text_color(p.muted)
                                .child("Add S3, Google Drive, FTP, SFTP or SSH to browse it here.")
                                .child(
                                    ui::button("first", "New connection", Look::Primary, cx)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.edit(None, false, window, cx)
                                        })),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .h(px(40.))
                    .px_3()
                    .border_t_1()
                    .border_color(p.line)
                    .text_size(px(12.))
                    .text_color(p.faint)
                    .child("Appearance")
                    .child(ui::segmented(
                        "appearance",
                        &[
                            (Appearance::System, "monitor", "System"),
                            (Appearance::Light, "sun", "Light"),
                            (Appearance::Dark, "moon", "Dark"),
                        ],
                        settings.appearance,
                        cx,
                        |appearance, _, _, cx| {
                            Settings::change(cx, |s| s.appearance = appearance);
                            theme::apply(cx);
                        },
                    )),
            )
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        Settings::change(cx, |s| s.sidebar_hidden = !s.sidebar_hidden);
    }

    fn toggle_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.logs = match self.logs {
            Some(_) => None,
            None => Some(cx.new(|cx| Logs::new(window, cx))),
        };
        cx.notify();
    }

    /// The thin bar at the bottom: the connection, the folder, and the log button.
    fn status(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let tab = self.tabs.get(self.active);
        let connection = tab.map(|tab| {
            let id = tab.source.id.clone();
            let (color, text, why) = match self.connections.get(&id) {
                _ if id == LOCAL => (p.ok, tab.source.name.clone(), None),
                Some(Connection::Connecting | Connection::Open { again: true, .. }) => (
                    p.warn,
                    format!("{}: connecting…", tab.source.name).into(),
                    None,
                ),
                Some(Connection::Open {
                    lost: Some(why), ..
                }) => {
                    let text = format!("{}: connection lost. Click to reconnect", tab.source.name);
                    (p.danger, text.into(), Some(why.clone()))
                }
                _ => (p.ok, format!("{}: connected", tab.source.name).into(), None),
            };
            div()
                .id("connection")
                .flex()
                .items_center()
                .gap_1p5()
                .px_1p5()
                .rounded(px(5.))
                .child(div().size(px(7.)).rounded_full().bg(color))
                .child(text)
                .when_some(why, |b, why: SharedString| {
                    b.text_color(p.danger)
                        .cursor_pointer()
                        .role(gpui::Role::Button)
                        .hover(|s| s.bg(p.hover))
                        .tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(why.clone()).build(window, cx)
                        })
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.reconnect(&id, window, cx)),
                        )
                })
        });
        let summary = match tab.map(|t| &t.content) {
            Some(Content::Files(b)) => b.read(cx).summary(),
            _ => String::new(),
        };
        let open = self.logs.is_some();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .h(px(26.))
            .px_1p5()
            .border_t_1()
            .border_color(p.line)
            .text_size(px(11.))
            .text_color(p.faint)
            .children(connection)
            .child(div().flex_1().truncate().child(summary))
            .child(
                icon_button(
                    "logs",
                    "scroll-text",
                    if open { "Hide logs" } else { "Show logs" },
                    true,
                    cx,
                )
                .size(px(20.))
                .when(open, |b| b.bg(p.active))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_logs(window, cx))),
            )
    }

    fn tab(&self, i: usize, tab: &Tab, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let on = i == self.active;
        let (title, image): (SharedString, _) = match &tab.content {
            Content::Files(b) => (b.read(cx).title(), tab.source.icon),
            Content::Terminal(_) => ("Terminal".into(), "terminal"),
        };
        let accent = tab.source.color.unwrap_or(p.accent);
        let hover = p.hover;
        div()
            .id(("tab", i))
            .group("tab")
            .relative()
            .flex()
            .flex_shrink(1.)
            .min_w(px(70.))
            .max_w(px(240.))
            .items_center()
            .gap_2()
            .h(px(30.))
            .pl_2p5()
            .pr_1()
            .rounded(px(8.))
            .border_1()
            .border_color(if on {
                p.line_strong
            } else {
                gpui::transparent_black()
            })
            .when(on, |b| {
                b.bg(p.raised).child(
                    div()
                        .absolute()
                        .top(px(-1.))
                        .left_2()
                        .right_2()
                        .h(px(2.))
                        .rounded_full()
                        .bg(accent),
                )
            })
            .when(!on, |b| b.hover(move |s| s.bg(hover)))
            .child(
                icon(image)
                    .size(px(14.))
                    .text_color(if on { p.fg } else { p.muted }),
            )
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        div()
                            .truncate()
                            .text_color(if on { p.fg } else { p.muted })
                            .child(title),
                    )
                    .when(tab.source.id != LOCAL, |b| {
                        b.child(
                            div()
                                .truncate()
                                .text_color(p.faint)
                                .child(tab.source.name.clone()),
                        )
                    }),
            )
            .child(
                div()
                    .id("close")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(20.))
                    .rounded(px(6.))
                    .hover(|s| s.bg(p.active))
                    .role(gpui::Role::Button)
                    .aria_label("Close tab")
                    .child(icon("x").size(px(12.)).text_color(p.faint))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close(i, window, cx)
                    })),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.activate(i, window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| this.close(i, window, cx)),
            )
            // Files dropped on a tab go to the folder it shows.
            .drag_over::<Dragged>(move |s, _, _, _| s.bg(p.accent_soft).border_color(p.accent))
            .on_drop(cx.listener(move |this, dragged: &Dragged, window, cx| {
                let Some(Tab {
                    content: Content::Files(to),
                    ..
                }) = this.tabs.get(i)
                else {
                    return;
                };
                let (from, rows) = browser::dropped(&dragged.0, cx);
                to.clone()
                    .update(cx, |b, cx| b.drop_here(from, rows, None, window, cx));
                this.activate(i, window, cx);
            }))
    }

    fn tab_bar(&mut self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| self.tab(i, t, cx).into_any_element())
            .collect();
        let hidden = cx.global::<Settings>().sidebar_hidden;
        // Without the sidebar, the buttons of the window are over the tabs.
        let buttons = hidden && cfg!(target_os = "macos") && !window.is_fullscreen();
        drag_window(div().id("tabs"))
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(px(44.))
            .px_2()
            .when(buttons, |b| b.pl(px(84.)))
            .border_b_1()
            .border_color(p.line)
            .when(hidden, |b| {
                b.child(
                    icon_button("show", "panel-left-open", "Show sidebar", true, cx)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                )
            })
            .children(tabs)
            .child(
                icon_button("new-tab", "plus", "New tab", true, cx)
                    .on_click(cx.listener(|this, _, window, cx| this.new_tab(window, cx))),
            )
    }

    /// The edge of the sidebar, to change its width.
    fn sidebar_edge(cx: &App) -> impl IntoElement + use<> {
        let width = cx.global::<Settings>().sidebar;
        edge("sidebar-edge", Edge::Sidebar)
            .top_0()
            .bottom_0()
            .left(px(width - 3.))
            .w(px(6.))
            .cursor_col_resize()
    }

    /// The panel with its upper edge, to change its height.
    fn log_panel(&self, window: &Window, cx: &App) -> Option<impl IntoElement + use<>> {
        let logs = self.logs.clone()?;
        let whole = f32::from(window.viewport_size().height);
        let height = cx.global::<Settings>().logs.unwrap_or(whole / 3.);
        Some(
            div()
                .relative()
                .flex_none()
                .h(px(height.clamp(LOGS_LEAST, (whole * 0.8).max(LOGS_LEAST))))
                .border_t_1()
                .border_color(cx.colors().line)
                .child(logs)
                .child(
                    edge("logs-edge", Edge::Logs)
                        .left_0()
                        .right_0()
                        .top(px(-3.))
                        .h(px(6.))
                        .cursor_row_resize(),
                ),
        )
    }
}

const LOGS_LEAST: f32 = 90.;

/// A border that is being dragged.
#[derive(Clone, Copy, PartialEq)]
enum Edge {
    Sidebar,
    Logs,
}

/// Nothing follows the mouse while a border is dragged.
struct Nothing;

impl Render for Nothing {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

fn edge(id: &'static str, which: Edge) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .absolute()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_drag(which, |_, _, _, cx| cx.new(|_| Nothing))
}

/// The top of the window has no title bar of its own on macOS: empty parts move it.
fn drag_window(el: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    if !cfg!(target_os = "macos") {
        return el;
    }
    el.on_mouse_down(MouseButton::Left, |e, window, _| {
        if e.click_count == 2 {
            window.titlebar_double_click();
        } else {
            window.start_window_move();
        }
    })
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors().clone();
        let content: AnyElement = match self.tabs.get(self.active).map(|t| &t.content) {
            Some(Content::Files(b)) => b.clone().into_any_element(),
            Some(Content::Terminal(t)) => t.clone().into_any_element(),
            None => div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(p.muted)
                .child("Choose a place or a connection on the left.")
                .into_any_element(),
        };
        let shown = !cx.global::<Settings>().sidebar_hidden;
        let sidebar = shown.then(|| self.sidebar(cx).into_any_element());
        let tabs = self.tab_bar(window, cx).into_any_element();
        let logs = self.log_panel(window, cx);
        let status = self.status(cx).into_any_element();
        div()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .text_color(p.fg)
            .text_size(px(13.))
            .line_height(px(18.))
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.new_tab(window, cx)))
            .on_action(
                cx.listener(|this, _: &CloseTab, window, cx| this.close(this.active, window, cx)),
            )
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle(1, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousTab, window, cx| this.cycle(-1, window, cx)))
            .on_action(
                cx.listener(|this, _: &NewConnection, window, cx| {
                    this.edit(None, false, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(cx.listener(|this, _: &ToggleLogs, window, cx| this.toggle_logs(window, cx)))
            .on_drag_move::<Edge>(|e, window, cx| {
                let (size, mouse) = (window.viewport_size(), e.event.position);
                match e.drag(cx) {
                    Edge::Sidebar => {
                        let most = (f32::from(size.width) * 0.45).max(200.);
                        let width = f32::from(mouse.x).clamp(200., most);
                        Settings::change(cx, |s| s.sidebar = width);
                    }
                    Edge::Logs => {
                        // The status bar is below the panel.
                        let height = f32::from(size.height - mouse.y) - 26.;
                        let most = (f32::from(size.height) * 0.8).max(LOGS_LEAST);
                        Settings::change(cx, |s| s.logs = Some(height.clamp(LOGS_LEAST, most)));
                    }
                }
            })
            .overflow_hidden()
            // Wider than the window: scaling up a small image blends its edges with nothing.
            .child(
                div().absolute().inset(px(-30.)).child(
                    img(p.ambient.clone())
                        .size_full()
                        .object_fit(ObjectFit::Fill),
                ),
            )
            .when(!cfg!(target_os = "macos"), |b| {
                b.child(gpui_component::TitleBar::new().child("Drive"))
            })
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .bg(p.bg)
                            .child(tabs)
                            .child(div().flex_1().min_h_0().child(content))
                            .children(logs)
                            .child(status),
                    )
                    .when(shown, |b| b.child(Self::sidebar_edge(cx))),
            )
            .child(self.transfers.clone())
    }
}

/// Asks before closing the app while files are being copied.
pub fn may_quit(window: &mut Window, cx: &mut App) -> bool {
    let running = hub(cx).read(cx).running();
    if running == 0 || window.has_active_dialog(cx) {
        return running == 0;
    }
    let answer = dialogs::confirm(
        "Stop copying and quit?",
        "Files are still being copied. The ones that are not finished will be missing at the \
         destination.",
        "Quit",
        Look::Danger,
        window,
        cx,
    );
    cx.spawn(async move |cx| {
        if answer.await.is_ok() {
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
    false
}
