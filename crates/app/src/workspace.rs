//! The window: connections on the left, tabs on the right.

use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use drive_core::{Entry, Provider, profile::Profile, providers::local, watched::Watched};
use gpui::{
    AnyElement, App, Context, DragMoveEvent, Entity, FocusHandle, Focusable, Global, IntoElement,
    MouseButton, NavigationDirection, ObjectFit, Render, SharedString, Subscription, Task, Window,
    actions, div, img, prelude::*, px, relative,
};
use gpui_component::{
    WindowExt,
    input::{Input, InputState},
    menu::{ContextMenuExt, PopupMenuItem},
    scroll::ScrollableElement,
};

use crate::{
    browser::{self, Browser, BrowserEvent, Dragged, Source},
    connect, connection_dialog, copy_to, dialogs,
    logs::Logs,
    runtime,
    settings::{Appearance, Settings},
    terminal::Terminal,
    theme::{self, Colors},
    thumbnails,
    transfers::{Transfers, hub, toast_error},
    ui::{self, Look, Slide, icon, icon_button},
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
        ToggleSplit,
        OtherPane,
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

/// A provider, and the folders from its root to where it opens.
pub type Home = (Arc<dyn Provider>, Vec<Entry>);

/// One side of a tab.
struct Pane {
    source: Source,
    content: Content,
    _events: Option<Subscription>,
}

/// One pane, or two next to each other.
struct Tab {
    panes: Vec<Pane>,
    /// The pane that was used last: the sidebar, the status bar and the keyboard go with it.
    focused: usize,
    /// How much of the width the left one of two gets.
    ratio: f32,
    /// How far the second pane is open.
    slide: Slide,
    /// A closed pane while it slides away, and its side.
    leaving: Option<(usize, Pane)>,
}

impl Tab {
    fn new(pane: Pane) -> Self {
        Self {
            panes: vec![pane],
            focused: 0,
            ratio: 0.5,
            slide: Slide::new(false),
            leaving: None,
        }
    }

    fn pane(&self) -> &Pane {
        &self.panes[self.focused]
    }

    fn is_split(&self) -> bool {
        self.panes.len() > 1
    }

    fn remove(&mut self, pane: usize, cx: &App) {
        self.leaving = Some((pane, self.panes.remove(pane)));
        self.slide.set(false, cx);
        self.focused = 0;
    }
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
    sidebar_slide: Slide,
    logs_slide: Slide,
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
            sidebar_slide: Slide::new(!cx.global::<Settings>().sidebar_hidden),
            logs_slide: Slide::new(false),
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this.go_to_place(0, window, cx);
        this
    }

    /// Everything files can be copied to, and whether it is ready.
    pub fn destinations(&self) -> Vec<(Source, bool)> {
        let ready =
            |p: &Profile| matches!(self.connections.get(&p.id), Some(Connection::Open { .. }));
        let connections = self.profiles.iter().map(|p| (source(p), ready(p)));
        std::iter::once((local_source(), true))
            .chain(connections)
            .collect()
    }

    /// Where a destination opens.
    pub fn home(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Home>> {
        if id == LOCAL {
            return Task::ready(Ok((local(cx), self.places[0].2.clone())));
        }
        let provider = self.connect(id, window, cx);
        cx.spawn(async move |_, cx| {
            let provider = provider.await?;
            let p = provider.clone();
            let start = cx.update(|cx| runtime::run(cx, async move { p.start().await }));
            Ok((provider, start.await?))
        })
    }

    pub fn reload_profiles(&mut self, cx: &mut Context<Self>) {
        self.profiles = connect::store(cx).list();
        for pane in self.tabs.iter_mut().flat_map(|t| &mut t.panes) {
            if let Some(profile) = self.profiles.iter().find(|p| p.id == pane.source.id) {
                pane.source = source(profile);
            }
        }
        cx.notify();
    }

    // Tabs.

    /// The tab in front.
    fn front(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    fn files(
        &self,
        source: Source,
        provider: Arc<dyn Provider>,
        path: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Pane {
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
                BrowserEvent::CopyTo => {
                    let (entries, path) = (b.selected_entries(), b.path.to_vec());
                    copy_to::open(cx.entity(), source, provider, entries, path, window, cx)
                }
            }
        });
        Pane {
            source,
            content: Content::Files(browser),
            _events: Some(events),
        }
    }

    fn open_files(
        &mut self,
        source: Source,
        provider: Arc<dyn Provider>,
        path: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.files(source, provider, path, window, cx);
        self.add(pane, window, cx);
    }

    /// Shows files where the sidebar opens them: in the used pane of a split tab, otherwise in
    /// a new tab.
    fn show_files(
        &mut self,
        source: Source,
        provider: Arc<dyn Provider>,
        path: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.front().is_some_and(Tab::is_split) {
            return self.open_files(source, provider, path, window, cx);
        }
        let pane = self.files(source, provider, path, window, cx);
        let tab = &mut self.tabs[self.active];
        tab.panes[tab.focused] = pane;
        self.activate(self.active, window, cx);
    }

    /// Splits the tab in front, with the same folder on both sides, or keeps only the used side.
    fn toggle_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.front() else { return };
        if tab.is_split() {
            return self.close_pane(self.active, 1 - tab.focused, window, cx);
        }
        let Content::Files(b) = &tab.pane().content else {
            return;
        };
        let b = b.read(cx);
        let (source, provider, path) = (b.source.clone(), b.provider.clone(), b.path.to_vec());
        let pane = self.files(source, provider, path, window, cx);
        let tab = &mut self.tabs[self.active];
        tab.panes.push(pane);
        tab.focused = 1;
        if tab.leaving.take().is_none() {
            tab.slide = Slide::new(false);
        }
        tab.slide.set(true, cx);
        self.activate(self.active, window, cx);
    }

    fn close_pane(&mut self, tab: usize, pane: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs[tab].remove(pane, cx);
        self.activate(self.active, window, cx);
    }

    fn other_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.focused = (tab.focused + 1) % tab.panes.len();
            self.activate(self.active, window, cx);
        }
    }

    fn open_terminal(
        &mut self,
        source: Source,
        provider: Arc<dyn Provider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal = cx.new(|cx| Terminal::new(provider, window, cx));
        let pane = Pane {
            source,
            content: Content::Terminal(terminal),
            _events: None,
        };
        self.add(pane, window, cx);
    }

    fn add(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        let at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(at, Tab::new(pane));
        self.activate(at, window, cx);
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = index;
        let handle = match self.tabs.get(index).map(|t| &t.pane().content) {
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
        match self.front().map(|t| t.pane().source.id.clone()) {
            Some(id) if id != LOCAL => self.open_connection(&id, true, window, cx),
            _ => {
                let path = self.places[0].2.clone();
                self.open_files(local_source(), local(cx), path, window, cx);
            }
        }
    }

    /// The files of a source that are open already, preferring the tab in front. A split tab
    /// in front only counts with the pane in use: the sidebar changes that one.
    fn find(&self, id: &str) -> Option<(usize, Entity<Browser>)> {
        let fits = |t: &Tab| match &t.pane().content {
            Content::Files(b) if t.pane().source.id == id => Some(b.clone()),
            _ => None,
        };
        let front = self.front();
        if let Some(b) = front.and_then(fits) {
            return Some((self.active, b));
        }
        if front.is_some_and(Tab::is_split) {
            return None;
        }
        let mut tabs = self.tabs.iter().enumerate();
        tabs.find_map(|(i, t)| Some((i, fits(t)?)))
    }

    fn go_to_place(&mut self, place: usize, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.places[place].2.clone();
        match self.find(LOCAL) {
            Some((i, b)) => {
                b.update(cx, |b, cx| b.go(path, cx));
                self.activate(i, window, cx);
            }
            None => self.show_files(local_source(), local(cx), path, window, cx),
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
        if !new_tab && let Some((i, _)) = self.find(id) {
            return self.activate(i, window, cx);
        }
        if matches!(self.connections.get(id), Some(Connection::Connecting)) {
            return;
        }
        let id = id.to_string();
        let provider = self.connect(&id, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = provider.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(provider) => this.start(id, provider, new_tab, window, cx),
                Err(e) => toast_error(&e, window, cx),
            });
        })
        .detach();
    }

    /// The provider of a connection, connecting first when needed.
    pub fn connect(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<dyn Provider>>> {
        match self.connections.get(id) {
            Some(Connection::Open { provider, .. }) => return Task::ready(Ok(provider.clone())),
            Some(Connection::Connecting) => {
                return Task::ready(Err(anyhow!("Still connecting. Try again in a moment.")));
            }
            _ => {}
        }
        let id = id.to_string();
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
            this.update(cx, |this, cx| {
                cx.notify();
                match result {
                    Ok((_, provider)) => {
                        this.keep(id, provider.clone(), cx);
                        Ok(provider as Arc<dyn Provider>)
                    }
                    Err(e) => {
                        let why = format!("{e:#}").into();
                        this.connections.insert(id, Connection::Failed(why));
                        Err(e)
                    }
                }
            })?
        })
    }

    pub fn connected(
        &mut self,
        id: String,
        provider: Arc<Watched>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.keep(id.clone(), provider.clone(), cx);
        self.start(id, provider, true, window, cx);
    }

    fn keep(&mut self, id: String, provider: Arc<Watched>, cx: &mut Context<Self>) {
        let _watch = self.watch(id.clone(), provider.clone(), cx);
        let connection = Connection::Open {
            provider,
            lost: None,
            again: false,
            _watch,
        };
        self.connections.insert(id, connection);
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
                        let panes = this.tabs.iter().flat_map(|t| &t.panes);
                        for pane in panes.filter(|p| p.source.id == id) {
                            if let Content::Files(b) = &pane.content {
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

    /// Shows the folder where the connection starts.
    fn start(
        &mut self,
        id: String,
        provider: Arc<dyn Provider>,
        new_tab: bool,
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
                Ok(path) if new_tab => this.open_files(source, provider, path, window, cx),
                Ok(path) => this.show_files(source, provider, path, window, cx),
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
        self.tabs.retain_mut(|t| {
            t.panes.retain(|p| p.source.id != id);
            t.leaving = None;
            t.focused = t.focused.min(t.panes.len().saturating_sub(1));
            !t.panes.is_empty()
        });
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
                if let Err(e) = thumbnails::forget(&id) {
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
            .h(px(32.))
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
        let active = self.front().is_some_and(|t| t.pane().source.id == id);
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
                        .icon(ui::menu_icon(image))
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
        let place = match self.front().map(Tab::pane) {
            Some(Pane {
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
        let open = !cx.global::<Settings>().sidebar_hidden;
        self.sidebar_slide.set(open, cx);
        cx.notify();
    }

    fn toggle_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.logs_slide.is_open();
        if open && self.logs.is_none() {
            self.logs = Some(cx.new(|cx| Logs::new(window, cx)));
        }
        self.logs_slide.set(open, cx);
        cx.notify();
    }

    /// The thin bar at the bottom: the connection, the folder, and the log button.
    fn status(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let tab = self.front().map(Tab::pane);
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
        let (summary, loading) = match tab.map(|t| &t.content) {
            Some(Content::Files(b)) => (b.read(cx).summary(), b.read(cx).is_loading()),
            _ => (String::new(), false),
        };
        let open = self.logs_slide.is_open();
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
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .when(loading, |b| {
                        b.child(ui::spinner().size(px(11.)).text_color(p.accent))
                    })
                    .child(div().truncate().child(summary)),
            )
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
        let source = &tab.pane().source;
        let titles = tab.panes.iter().map(|pane| match &pane.content {
            Content::Files(b) => b.read(cx).title(),
            Content::Terminal(_) => "Terminal".into(),
        });
        let title: SharedString = titles.collect::<Vec<_>>().join("  |  ").into();
        let image = match tab.pane().content {
            _ if tab.is_split() => "columns-2",
            Content::Files(_) => source.icon,
            Content::Terminal(_) => "terminal",
        };
        let accent = source.color.unwrap_or(p.accent);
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
                    .when(source.id != LOCAL && !tab.is_split(), |b| {
                        b.child(
                            div()
                                .truncate()
                                .text_color(p.faint)
                                .child(source.name.clone()),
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
                let Some(Content::Files(to)) = this.tabs.get(i).map(|t| &t.pane().content) else {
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
        let sidebar = self.sidebar_slide.at(cx);
        let width = cx.global::<Settings>().sidebar * sidebar;
        // Without the sidebar, the buttons of the window are over the tabs.
        let buttons = width < 76. && cfg!(target_os = "macos") && !window.is_fullscreen();
        drag_window(div().id("tabs"))
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(px(44.))
            .px_2()
            .when(buttons, |b| b.pl(px(84. - width)))
            .border_b_1()
            .border_color(p.line)
            .when(sidebar < 1., |b| {
                b.child(
                    icon_button("show", "panel-left-open", "Show sidebar", true, cx)
                        .overflow_hidden()
                        .w(px(28. * (1. - sidebar)))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                )
            })
            .children(tabs)
            .child(
                icon_button("new-tab", "plus", "New tab", true, cx)
                    .on_click(cx.listener(|this, _, window, cx| this.new_tab(window, cx))),
            )
            .children(self.split_button(cx))
    }

    fn split_button(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let tab = self.front()?;
        let split = tab.is_split();
        if !split && matches!(tab.pane().content, Content::Terminal(_)) {
            return None;
        }
        let tip = if split {
            "Close the other side"
        } else {
            "Split"
        };
        let active = cx.colors().active;
        Some(
            icon_button("split", "columns-2", tip, true, cx)
                .ml_auto()
                .when(split, |b| b.bg(active))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_split(window, cx))),
        )
    }

    /// The tab in front: its files or terminal, or two of them next to each other.
    fn content(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let p = cx.colors().clone();
        let show = |content: &Content| match content {
            Content::Files(b) => b.clone().into_any_element(),
            Content::Terminal(t) => t.clone().into_any_element(),
        };
        let Some(tab) = self.front() else {
            return div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(p.muted)
                .child("Choose a place or a connection on the left.")
                .into_any_element();
        };
        // What is drawn: the side, the pane, and its place in the tab unless it is leaving.
        let live = |i: usize| (&tab.panes[i], Some(i));
        let (sides, moving) = match &tab.leaving {
            Some((0, pane)) => ([(pane, None), live(0)], 0),
            Some((_, pane)) => ([live(0), (pane, None)], 1),
            None if tab.is_split() => ([live(0), live(1)], 1),
            None => return show(&tab.pane().content),
        };
        let open = tab.slide.step(window, cx);
        let left = match moving {
            0 => tab.ratio * open,
            _ => 1. - (1. - tab.ratio) * open,
        };
        // The moving side keeps its full width, and the window cuts it.
        let sidebar = cx.global::<Settings>().sidebar * self.sidebar_slide.at(cx);
        let whole = f32::from(window.viewport_size().width) - sidebar;
        let full = whole * [tab.ratio, 1. - tab.ratio][moving];
        let index = self.active;
        let panes = sides.into_iter().enumerate().map(|(side, (pane, at))| {
            let on = at == Some(tab.focused);
            let accent = pane.source.color.unwrap_or(p.accent);
            // Two folders look alike: this says which connection each one is on.
            let head = div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .overflow_hidden()
                .h(px(if side == moving { 28. } else { 28. * open }))
                .pl_3()
                .pr_1()
                .border_t_2()
                .border_color(if on {
                    accent
                } else {
                    gpui::transparent_black()
                })
                .text_size(px(12.))
                .text_color(if on { p.fg } else { p.muted })
                .child(icon(pane.source.icon).size(px(13.)).text_color(p.muted))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(pane.source.name.clone()),
                )
                .child(
                    icon_button("close-pane", "x", "Close this side", true, cx)
                        .size(px(20.))
                        .when_some(at, |b, i| {
                            b.on_click(cx.listener(move |this, _, window, cx| {
                                this.close_pane(index, i, window, cx)
                            }))
                        }),
                );
            let body = div()
                .flex()
                .flex_col()
                .h_full()
                .map(|b| match side == moving && open < 1. {
                    true => b.flex_none().w(px(full)),
                    false => b.w_full(),
                })
                .child(head)
                .child(div().flex_1().min_h_0().child(show(&pane.content)));
            div()
                .id(("pane", side))
                .flex()
                .h_full()
                .min_w_0()
                .overflow_hidden()
                .map(|b| match side {
                    0 => b.flex_none().justify_end().w(relative(left)),
                    _ => b.flex_1().border_l_1().border_color(p.line),
                })
                .when_some(at, |b, i| {
                    b.capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                        if let Some(tab) = this.tabs.get_mut(index)
                            && tab.is_split()
                            && tab.focused != i
                        {
                            tab.focused = i;
                            this.activate(index, window, cx);
                        }
                    }))
                })
                .child(body)
        });
        div()
            .relative()
            .flex()
            .size_full()
            .children(panes.collect::<Vec<_>>())
            .when(open == 1., |b| {
                b.child(
                    edge("split-edge", Edge::Split)
                        .top_0()
                        .bottom_0()
                        .left(relative(tab.ratio))
                        .ml(px(-3.))
                        .w(px(6.))
                        .cursor_col_resize(),
                )
            })
            .into_any_element()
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
        let height = height.clamp(LOGS_LEAST, (whole * 0.8).max(LOGS_LEAST));
        let open = self.logs_slide.step(window, cx);
        Some(
            div()
                .relative()
                .flex_none()
                .h(px(height * open))
                .when(open < 1., |b| b.overflow_hidden())
                .border_t_1()
                .border_color(cx.colors().line)
                .child(div().h(px(height)).child(logs))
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
    Split,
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
        // What has slid away is gone.
        if !self.logs_slide.is_open() && self.logs_slide.at(cx) == 0. {
            self.logs = None;
        }
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            if i != self.active || tab.slide.at(cx) == 0. {
                tab.leaving = None;
            }
        }
        let content = self.content(window, cx);
        let open = self.sidebar_slide.step(window, cx);
        let width = cx.global::<Settings>().sidebar * open;
        let sidebar = (open > 0.).then(|| {
            div()
                .flex()
                .flex_none()
                .justify_end()
                .overflow_hidden()
                .w(px(width))
                .h_full()
                .child(self.sidebar(cx))
        });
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
            .on_action(
                cx.listener(|this, _: &ToggleSplit, window, cx| this.toggle_split(window, cx)),
            )
            .on_action(cx.listener(|this, _: &OtherPane, window, cx| this.other_pane(window, cx)))
            // The side buttons of a mouse. A pane under the pointer has already become the used one.
            .map(|b| {
                let buttons = [
                    (NavigationDirection::Back, false),
                    (NavigationDirection::Forward, true),
                ];
                buttons.into_iter().fold(b, |b, (direction, forward)| {
                    b.on_mouse_down(
                        MouseButton::Navigate(direction),
                        cx.listener(move |this, _, _, cx| {
                            if let Some(Content::Files(b)) = this.front().map(|t| &t.pane().content)
                            {
                                b.update(cx, |b, cx| b.step(forward, cx));
                            }
                        }),
                    )
                })
            })
            .on_drag_move::<Edge>(cx.listener(|this, e: &DragMoveEvent<Edge>, window, cx| {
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
                    Edge::Split => {
                        let settings = cx.global::<Settings>();
                        let left = match settings.sidebar_hidden {
                            true => 0.,
                            false => settings.sidebar,
                        };
                        let at = (f32::from(mouse.x) - left) / (f32::from(size.width) - left);
                        if let Some(tab) = this.tabs.get_mut(this.active) {
                            tab.ratio = at.clamp(0.2, 0.8);
                            cx.notify();
                        }
                    }
                }
            }))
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
                    .when(open == 1., |b| b.child(Self::sidebar_edge(cx))),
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
