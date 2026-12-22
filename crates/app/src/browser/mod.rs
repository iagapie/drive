//! One tab: a provider's folders in one of four views. This file is the model: where the
//! tab is, what is listed and selected, and what the commands do. `views.rs` draws it.

mod menu;
mod views;

pub use views::dropped;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use drive_core::{Entry, Provider, provider, providers::local, transfer::Target};
use futures::FutureExt;
use gpui::{
    App, ClickEvent, ClipboardEntry, ClipboardItem, Context, EventEmitter, FocusHandle, Focusable,
    Global, Modifiers, RenderImage, ScrollHandle, ScrollStrategy, SharedString, Subscription, Task,
    UniformListScrollHandle, Window, actions,
};
use serde::{Deserialize, Serialize};

use crate::{
    dialogs, open_with, properties, runtime,
    settings::Settings,
    sort::{Key, Sort},
    thumbnails,
    transfers::{self, changed, hub, toast, toast_error},
    ui::Look,
};

actions!(
    browser,
    [
        Back,
        Forward,
        Up,
        Refresh,
        OpenSelected,
        SelectAll,
        Copy,
        CopyPath,
        CopyTo,
        Paste,
        Delete,
        Rename,
        NewFolder,
        Properties,
        NextRow,
        PreviousRow,
        NextColumn,
        PreviousColumn,
        ExtendNext,
        ExtendPrevious,
        FirstRow,
        LastRow,
        ClearSelection,
        ViewIcons,
        ViewList,
        ViewTree,
        ViewColumns,
        ToggleHidden,
    ]
);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    Icons,
    #[default]
    List,
    Tree,
    Columns,
}

/// What a tab belongs to: a connection, or this computer.
#[derive(Clone)]
pub struct Source {
    pub id: String,
    pub name: SharedString,
    pub icon: &'static str,
    pub color: Option<gpui::Hsla>,
}

/// Copied entries, waiting to be pasted. The system clipboard gets their names, so that
/// whatever is copied later in another app wins.
struct Clip {
    provider: Arc<dyn Provider>,
    entries: Vec<Entry>,
}
#[derive(Default)]
pub struct Clipboard(Option<Clip>);
impl Global for Clipboard {}

/// What is dragged inside the app: the selection of a tab.
pub struct Dragged(pub gpui::Entity<Browser>);

pub enum BrowserEvent {
    OpenTab(Vec<Entry>),
    OpenTerminal,
    /// The user wants to choose where the selection is copied to.
    CopyTo,
    /// The folder changed, and with it the title of the tab.
    Moved,
}

/// The folders from the root to one of them.
pub type Trail = Rc<Vec<Entry>>;

#[derive(Clone)]
pub struct Row {
    pub entry: Entry,
    /// The folders it is in.
    trail: Trail,
    /// How deep in the tree view.
    depth: usize,
}

#[derive(Default)]
struct Folder {
    entries: Vec<Entry>,
    error: Option<SharedString>,
    ready: bool,
    loading: Option<Task<()>>,
}

pub struct Browser {
    pub source: Source,
    pub provider: Arc<dyn Provider>,
    pub path: Trail,
    back: Vec<Trail>,
    forward: Vec<Trail>,
    /// Listed folders by id: the current one, those above it and the expanded ones.
    folders: HashMap<String, Folder>,
    expanded: HashSet<String>,
    /// What the current folder (and the tree below it) shows, in order.
    rows: Rc<Vec<Row>>,
    selected: HashSet<String>,
    /// Where shift-selection starts, and where the keyboard is.
    anchor: Option<String>,
    cursor: Option<String>,
    view: View,
    sort: Sort,
    hidden: bool,
    /// The press that started on something selected may be the start of a drag, so what it
    /// does to the selection waits for the release.
    pressed_selected: bool,
    /// The right press that is being handled was on a row.
    right_on_row: bool,
    /// How wide the view is; set while drawing.
    width: f32,
    /// Pictures of the image files that were drawn, by [`thumbnails::key`].
    pictures: HashMap<u64, Picture>,
    /// The ones the last drawing asked for.
    drawn: HashSet<u64>,
    /// How many icons fit next to each other.
    across: usize,
    /// Local copies for dragging out, of these entries.
    staged: Option<(Vec<Entry>, Staged)>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    columns_scroll: ScrollHandle,
    table_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

enum Picture {
    /// Its turn comes when others are loaded.
    Waiting,
    Loading {
        _work: Task<()>,
    },
    Ready(Arc<RenderImage>),
    Failed,
}

enum Staged {
    Working,
    Ready(Vec<PathBuf>),
}

impl EventEmitter<BrowserEvent> for Browser {}

impl Focusable for Browser {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Browser {
    pub fn new(
        source: Source,
        provider: Arc<dyn Provider>,
        path: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = cx.global::<Settings>().clone();
        let subscriptions = vec![
            cx.subscribe(
                &hub(cx),
                |this: &mut Self, _, e: &transfers::Changed, cx| {
                    if Arc::ptr_eq(&e.provider, &this.provider) && this.folders.contains_key(&e.dir)
                    {
                        this.load(&e.dir.clone(), cx);
                    }
                },
            ),
            cx.observe_global::<Settings>(|this, cx| {
                let hidden = cx.global::<Settings>().hidden_files;
                if this.hidden != hidden {
                    this.hidden = hidden;
                    this.rebuild(cx);
                }
            }),
            // Other programs change local files while this window is in the background.
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() && this.is_local() {
                    this.refresh(cx);
                }
            }),
            cx.on_release(|this, cx| this.keep_pictures(|_, _| false, cx)),
        ];
        let mut this = Self {
            source,
            provider,
            path: Rc::new(path),
            back: vec![],
            forward: vec![],
            folders: HashMap::new(),
            expanded: HashSet::new(),
            rows: Rc::default(),
            selected: HashSet::new(),
            anchor: None,
            cursor: None,
            view: settings.view,
            sort: settings.sort,
            hidden: settings.hidden_files,
            pressed_selected: false,
            right_on_row: false,
            width: 0.,
            pictures: HashMap::new(),
            drawn: HashSet::new(),
            across: 1,
            staged: None,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            columns_scroll: ScrollHandle::new(),
            table_scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.show(cx);
        this
    }

    pub fn is_local(&self) -> bool {
        self.source.id == crate::workspace::LOCAL
    }

    pub fn title(&self) -> SharedString {
        self.path
            .last()
            .map_or_else(SharedString::default, |e| e.name.clone().into())
    }

    pub fn current(&self) -> &str {
        self.path.last().map_or("", |e| &e.id)
    }

    /// The folder that new things go to: in the columns view, the selected one is open.
    fn here(&self) -> Vec<Entry> {
        let mut here = self.path.to_vec();
        here.extend(self.open_column().map(|r| r.entry.clone()));
        here
    }

    /// The folder whose contents the columns view shows after the current one.
    fn open_column(&self) -> Option<&Row> {
        if self.view != View::Columns || self.selected.len() != 1 {
            return None;
        }
        self.rows
            .iter()
            .find(|r| r.entry.is_dir() && self.selected.contains(&r.entry.id))
    }

    fn target(&self, trail: &[Entry]) -> Target {
        Target {
            provider: self.provider.clone(),
            path: trail.iter().map(|e| e.id.clone()).collect(),
        }
    }

    // Moving around.

    pub fn go(&mut self, path: Vec<Entry>, cx: &mut Context<Self>) {
        if path.last().map(|e| &e.id) == self.path.last().map(|e| &e.id) {
            return self.refresh(cx);
        }
        self.back
            .push(std::mem::replace(&mut self.path, Rc::new(path)));
        self.forward.clear();
        self.show(cx);
    }

    pub fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let (from, to) = match forward {
            true => (&mut self.forward, &mut self.back),
            false => (&mut self.back, &mut self.forward),
        };
        let Some(path) = from.pop() else { return };
        to.push(std::mem::replace(&mut self.path, path));
        self.show(cx);
    }

    fn up(&mut self, cx: &mut Context<Self>) {
        if self.path.len() < 2 {
            return;
        }
        let left = self.current().to_string();
        self.go(self.path[..self.path.len() - 1].to_vec(), cx);
        self.select_only(&left, cx);
    }

    /// Starts over in the current folder.
    fn show(&mut self, cx: &mut Context<Self>) {
        self.selected.clear();
        (self.anchor, self.cursor) = (None, None);
        // Keep what is still on the way here; the rest is listed again when needed.
        let keep: HashSet<_> = self.path.iter().map(|e| e.id.clone()).collect();
        self.folders.retain(|id, _| keep.contains(id));
        self.expanded.clear();
        self.keep_pictures(|_, _| false, cx);
        self.scroll = UniformListScrollHandle::new();
        self.rebuild(cx);
        let id = self.current().to_string();
        self.load(&id, cx);
        if self.view == View::Columns {
            self.load_columns(cx);
        }
        cx.emit(BrowserEvent::Moved);
    }

    fn load_columns(&mut self, cx: &mut Context<Self>) {
        for e in self.path.clone().iter() {
            self.load_once(&e.id, cx);
        }
        self.columns_scroll.scroll_to_item(self.path.len() - 1);
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.keep_pictures(|_, p| !matches!(p, Picture::Failed), cx);
        for id in self.folders.keys().cloned().collect::<Vec<_>>() {
            self.load(&id, cx);
        }
    }

    /// The picture of an image file. It is loaded when it is drawn for the first time, a few
    /// at once. Empty for files without one.
    fn picture(&mut self, e: &Entry, cx: &mut Context<Self>) -> Option<&Picture> {
        const AT_ONCE: usize = 4;
        let local = self.is_local();
        if !local && !cx.global::<Settings>().thumbnails {
            return None;
        }
        let key = thumbnails::key(e, local)?;
        self.drawn.insert(key);
        let busy = self.pictures.values();
        let busy = busy
            .filter(|p| matches!(p, Picture::Loading { .. }))
            .count();
        let picture = self.pictures.entry(key).or_insert(Picture::Waiting);
        if busy < AT_ONCE && matches!(picture, Picture::Waiting) {
            let (source, provider) = (self.source.id.clone(), self.provider.clone());
            let load = thumbnails::load(source, key, provider, e.clone(), cx.svg_renderer());
            let load = runtime::run(cx, load);
            let work = cx.spawn(async move |this, cx| {
                let result = load.await;
                let _ = this.update(cx, |this, cx| {
                    let picture = result.map_or(Picture::Failed, Picture::Ready);
                    this.pictures.insert(key, picture);
                    cx.notify();
                });
            });
            *picture = Picture::Loading { _work: work };
        }
        Some(picture)
    }

    /// Stops loading the pictures that were scrolled away, and forgets old ones when there are
    /// many: they are still in the cache.
    fn tidy_pictures(&mut self, cx: &mut Context<Self>) {
        const MANY: usize = 500;
        let drawn = std::mem::take(&mut self.drawn);
        let many = self.pictures.len() > MANY;
        self.keep_pictures(
            |key, p| drawn.contains(key) || !many && matches!(p, Picture::Ready(_)),
            cx,
        );
    }

    fn keep_pictures(&mut self, keep: impl Fn(&u64, &Picture) -> bool, cx: &mut App) {
        for (_, picture) in self.pictures.extract_if(|key, p| !keep(key, p)) {
            if let Picture::Ready(image) = picture {
                cx.drop_image(image, None);
            }
        }
    }

    fn load_once(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.folders.contains_key(id) {
            self.load(id, cx);
        }
    }

    /// Lists a folder; what it had stays visible meanwhile.
    fn load(&mut self, id: &str, cx: &mut Context<Self>) {
        let (provider, dir) = (self.provider.clone(), id.to_string());
        let list = runtime::run(cx, async move { provider.list(&dir).await });
        let key = id.to_string();
        let task = cx.spawn(async move |this, cx| {
            let result = list.await;
            let _ = this.update(cx, |this, cx| {
                let sort = this.sort;
                let Some(folder) = this.folders.get_mut(&key) else {
                    return;
                };
                folder.loading = None;
                folder.ready = true;
                match result {
                    Ok(mut entries) => {
                        sort.apply(&mut entries);
                        folder.entries = entries;
                        folder.error = None;
                    }
                    Err(e) => {
                        folder.entries.clear();
                        folder.error = Some(format!("{e:#}").into());
                    }
                }
                this.rebuild(cx);
            });
        });
        self.folders.entry(id.into()).or_default().loading = Some(task);
        cx.notify();
    }

    /// Works out the rows from what is listed.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        fn add(b: &Browser, dir: &str, trail: &Trail, depth: usize, rows: &mut Vec<Row>) {
            let Some(folder) = b.folders.get(dir) else {
                return;
            };
            for e in b.visible(&folder.entries) {
                rows.push(Row {
                    entry: e.clone(),
                    trail: trail.clone(),
                    depth,
                });
                // A link may lead back up: its folder is shown only once on the way down.
                let around = || trail.iter().any(|t| t.id == e.id);
                if b.view == View::Tree && e.is_dir() && b.expanded.contains(&e.id) && !around() {
                    let mut inside = trail.to_vec();
                    inside.push(e.clone());
                    add(b, &e.id, &Rc::new(inside), depth + 1, rows);
                }
            }
        }
        let mut rows = Vec::new();
        add(self, self.current(), &self.path, 0, &mut rows);
        let ids: HashSet<_> = rows.iter().map(|r| &r.entry.id).collect();
        self.selected.retain(|id| ids.contains(id));
        self.rows = Rc::new(rows);
        cx.notify();
    }

    fn visible<'a>(&self, entries: &'a [Entry]) -> impl Iterator<Item = &'a Entry> + use<'a> {
        let hidden = self.hidden;
        entries
            .iter()
            .filter(move |e| hidden || !e.name.starts_with('.'))
    }

    fn set_view(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = view;
        self.expanded.clear();
        self.rebuild(cx);
        if view == View::Columns {
            self.load_columns(cx);
            self.open_selected_column(cx);
        }
        Settings::change(cx, |s| s.view = view);
    }

    fn set_sort(&mut self, key: Key, cx: &mut Context<Self>) {
        // Again on the same column turns the order around. Dates and sizes start with the
        // largest, which is what one looks for.
        let first = matches!(key, Key::Modified | Key::Size);
        let descending = if self.sort.key == key {
            !self.sort.descending
        } else {
            first
        };
        self.sort = Sort { key, descending };
        let sort = self.sort;
        self.folders
            .values_mut()
            .for_each(|f| sort.apply(&mut f.entries));
        self.rebuild(cx);
        Settings::change(cx, |s| s.sort = sort);
    }

    fn toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.expanded.remove(id) {
            self.expanded.insert(id.into());
            self.load_once(id, cx);
        }
        self.rebuild(cx);
    }

    // Selecting.

    fn index(&self, id: &Option<String>) -> Option<usize> {
        let id = id.as_ref()?;
        self.rows.iter().position(|r| r.entry.id == *id)
    }

    pub fn selection(&self) -> Vec<&Row> {
        self.rows
            .iter()
            .filter(|r| self.selected.contains(&r.entry.id))
            .collect()
    }

    pub fn selected_entries(&self) -> Vec<Entry> {
        self.selection()
            .into_iter()
            .map(|r| r.entry.clone())
            .collect()
    }

    fn select_only(&mut self, id: &str, cx: &mut Context<Self>) {
        self.selected = HashSet::from([id.to_string()]);
        (self.anchor, self.cursor) = (Some(id.into()), Some(id.into()));
        self.open_selected_column(cx);
        cx.notify();
    }

    fn select_range(&mut self, to: usize, cx: &mut Context<Self>) {
        let from = self.index(&self.anchor).unwrap_or(to);
        let range = from.min(to)..=from.max(to);
        self.selected = self.rows[range]
            .iter()
            .map(|r| r.entry.id.clone())
            .collect();
        self.cursor = Some(self.rows[to].entry.id.clone());
        cx.notify();
    }

    fn open_selected_column(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.open_column().map(|r| r.entry.id.clone()) {
            self.load_once(&id, cx);
            self.columns_scroll.scroll_to_item(self.path.len());
        }
    }

    /// The mouse went down on a row.
    fn press(&mut self, id: &str, keys: Modifiers, cx: &mut Context<Self>) {
        self.pressed_selected = self.selected.contains(id);
        if self.pressed_selected && !keys.shift {
            return;
        }
        if keys.shift {
            if let Some(to) = self.index(&Some(id.into())) {
                self.select_range(to, cx);
            }
        } else if keys.secondary(cx) {
            self.selected.insert(id.into());
            (self.anchor, self.cursor) = (Some(id.into()), Some(id.into()));
            cx.notify();
        } else {
            self.select_only(id, cx);
        }
    }

    /// The mouse came up on the same row, without dragging.
    fn click(&mut self, id: &str, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = event.modifiers();
        if event.click_count() == 2 {
            return self.open(window, cx);
        }
        if !self.pressed_selected || keys.shift {
            return;
        }
        if keys.secondary(cx) {
            self.selected.remove(id);
            cx.notify();
        } else {
            self.select_only(id, cx);
        }
    }

    /// In the columns view, makes the column of a row the current folder. The other views stay
    /// where they are, also for a row inside an open branch of the tree.
    fn focus_column(&mut self, trail: &Trail, cx: &mut Context<Self>) {
        if self.view == View::Columns
            && trail.last().map(|e| &e.id) != self.path.last().map(|e| &e.id)
        {
            self.back
                .push(std::mem::replace(&mut self.path, trail.clone()));
            self.forward.clear();
            self.selected.clear();
            self.rebuild(cx);
            cx.emit(BrowserEvent::Moved);
        }
    }

    fn move_cursor(&mut self, by: isize, extend: bool, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() - 1;
        let to = match self.index(&self.cursor) {
            Some(at) => at.saturating_add_signed(by).min(last),
            None if by < 0 => last,
            None => 0,
        };
        if extend {
            self.select_range(to, cx);
        } else {
            let id = self.rows[to].entry.id.clone();
            self.select_only(&id, cx);
        }
        let line = if self.view == View::Icons {
            to / self.across
        } else {
            to
        };
        self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
    }

    /// How far the row below is.
    fn line(&self) -> isize {
        if self.view == View::Icons {
            self.across as isize
        } else {
            1
        }
    }

    /// Left and right mean something else in every view.
    fn move_sideways(&mut self, right: bool, cx: &mut Context<Self>) {
        let row = self.index(&self.cursor).map(|i| self.rows[i].clone());
        match (self.view, row) {
            (View::Icons, _) => self.move_cursor(if right { 1 } else { -1 }, false, cx),
            (View::Tree, Some(row)) => {
                let open = self.expanded.contains(&row.entry.id);
                if row.entry.is_dir() && open != right {
                    self.toggle(&row.entry.id, cx);
                } else if !right && row.depth > 0 {
                    let parent = row.trail.last().map(|e| e.id.clone()).unwrap_or_default();
                    self.select_only(&parent, cx);
                }
            }
            (View::Columns, Some(row)) if right && row.entry.is_dir() => {
                let mut trail = row.trail.to_vec();
                trail.push(row.entry);
                self.focus_column(&Rc::new(trail), cx);
                self.move_cursor(0, false, cx);
            }
            (View::Columns, _) if !right && self.path.len() > 1 => {
                let left = self.current().to_string();
                self.focus_column(&Rc::new(self.path[..self.path.len() - 1].to_vec()), cx);
                self.select_only(&left, cx);
            }
            _ => {}
        }
    }

    // Commands.

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows: Vec<Row> = self.selection().into_iter().cloned().collect();
        match rows.as_slice() {
            [row] if row.entry.is_dir() => {
                let mut trail = row.trail.to_vec();
                trail.push(row.entry.clone());
                self.go(trail, cx);
            }
            [] => {}
            rows => {
                let files = rows.iter().filter(|r| !r.entry.is_dir());
                self.open_files(files.map(|r| r.entry.clone()).collect(), None, window, cx);
            }
        }
    }

    /// Opens files in their usual application, or in a chosen one.
    fn open_files(
        &mut self,
        files: Vec<Entry>,
        app: Option<open_with::Application>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if files.is_empty() {
            return;
        }
        let remote = !self.is_local();
        transfers::stage(
            self.provider.clone(),
            files,
            window,
            cx,
            move |paths, window, cx| {
                if remote {
                    toast("Opened a copy. Changes to it are not uploaded.", window, cx);
                }
                let result = match app {
                    Some(app) => app.open(&paths),
                    None => {
                        paths.iter().for_each(|p| cx.open_with_system(p));
                        Ok(())
                    }
                };
                if let Err(e) = result {
                    toast_error(&e, window, cx);
                }
            },
        );
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let entries = self.selected_entries();
        if entries.is_empty() {
            return;
        }
        let names = entries
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(names));
        cx.set_global(Clipboard(Some(Clip {
            provider: self.provider.clone(),
            entries,
        })));
    }

    /// The full paths as text: one on every line. Without a selection, the folder's own.
    fn copy_path(&mut self, cx: &mut Context<Self>) {
        let mut paths: Vec<_> = self
            .selection()
            .into_iter()
            .map(|r| {
                let mut trail = r.trail.to_vec();
                trail.push(r.entry.clone());
                self.provider.path(&trail)
            })
            .collect();
        if paths.is_empty() {
            paths.push(self.provider.path(&self.path));
        }
        cx.write_to_clipboard(ClipboardItem::new_string(paths.join("\n")));
    }

    fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let to = self.here();
        let item = cx.read_from_clipboard();
        let files = item.iter().flat_map(|i| i.entries()).find_map(|e| match e {
            ClipboardEntry::ExternalPaths(paths) if !paths.paths().is_empty() => {
                Some(paths.paths())
            }
            _ => None,
        });
        if let Some(files) = files {
            return self.add_files(files, &to, window, cx);
        }
        if let Some(clip) = &cx.global::<Clipboard>().0 {
            let (from, entries) = (clip.provider.clone(), clip.entries.clone());
            transfers::copy(from, entries, self.target(&to), window, cx);
        }
    }

    pub fn can_paste(cx: &App) -> bool {
        cx.global::<Clipboard>().0.is_some()
            || cx.read_from_clipboard().is_some_and(|item| {
                item.entries()
                    .iter()
                    .any(|e| matches!(e, ClipboardEntry::ExternalPaths(_)))
            })
    }

    /// Copies files of this computer, dropped or pasted from another app.
    fn add_files(
        &mut self,
        files: &[PathBuf],
        to: &[Entry],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = files
            .iter()
            .map(|p| local::stat(p))
            .collect::<anyhow::Result<Vec<_>>>();
        match entries {
            Ok(entries) => {
                let from = crate::workspace::local(cx);
                transfers::copy(from, entries, self.target(to), window, cx);
            }
            Err(e) => toast_error(&e, window, cx),
        }
    }

    /// Copies what another tab (or this one) drags onto a folder of this tab.
    pub fn drop_here(
        &mut self,
        from: Arc<dyn Provider>,
        rows: Vec<Row>,
        to: Option<&Row>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut trail = self.path.to_vec();
        if let Some(row) = to {
            trail = row.trail.to_vec();
            trail.push(row.entry.clone());
        }
        let dir = trail.last().map(|e| e.id.clone());
        // Letting go where it came from is a change of mind, not a request for duplicates.
        let same = Arc::ptr_eq(&from, &self.provider);
        let moved = |r: &Row| {
            !same
                || Some(&r.entry.id) != dir.as_ref()
                    && r.trail.last().map(|e| &e.id) != dir.as_ref()
        };
        let entries: Vec<_> = rows.into_iter().filter(moved).map(|r| r.entry).collect();
        if !entries.is_empty() {
            transfers::copy(from, entries, self.target(&trail), window, cx);
        }
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows: Vec<Row> = self.selection().into_iter().cloned().collect();
        if rows.is_empty() {
            return;
        }
        let provider = self.provider.clone();
        let what = transfers::describe(&rows.iter().map(|r| r.entry.clone()).collect::<Vec<_>>());
        let (title, text, yes) = if provider.removes_forever() {
            (
                format!("Delete {what}?"),
                "This cannot be undone: this connection has no trash. Folders are deleted with \
                 everything in them.",
                "Delete forever",
            )
        } else {
            (
                format!("Move {what} to the trash?"),
                "You can put it back from there.",
                "Move to trash",
            )
        };
        let answer = dialogs::confirm(title, text, yes, Look::Danger, window, cx);
        cx.spawn_in(window, async move |_, cx| {
            if answer.await.is_err() {
                return;
            }
            let p = provider.clone();
            let entries: Vec<_> = rows.iter().map(|r| r.entry.clone()).collect();
            let work = async move {
                for entry in &entries {
                    p.remove(entry).await?;
                }
                anyhow::Ok(())
            };
            let Ok(job) = cx.update(|_, cx| runtime::run(cx, work)) else {
                return;
            };
            let result = job.await;
            let _ = cx.update(|window, cx| {
                // Also after a failure: some may be gone.
                let dirs: HashSet<_> = rows
                    .iter()
                    .filter_map(|r| r.trail.last())
                    .map(|e| &e.id)
                    .collect();
                dirs.into_iter().for_each(|dir| changed(&provider, dir, cx));
                if let Err(e) = result {
                    toast_error(&e, window, cx);
                }
            });
        })
        .detach();
    }

    fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let [row] = self.selection()[..] else { return };
        let row = row.clone();
        let Some(dir) = row.trail.last().map(|e| e.id.clone()) else {
            return;
        };
        let provider = self.provider.clone();
        // The extension stays unless the user goes for it.
        let name = row.entry.name.clone();
        let stem = match name.rfind('.') {
            Some(at) if at > 0 && !row.entry.is_dir() => at,
            _ => name.len(),
        };
        dialogs::name(
            "Rename",
            &name,
            stem,
            "Rename",
            window,
            cx,
            move |name, window, cx| {
                let (p, d, e) = (provider.clone(), dir.clone(), row.entry.clone());
                let work = async move { provider::rename(p.as_ref(), &d, &e, &name).await };
                finish(work, provider.clone(), dir.clone(), window, cx);
            },
        );
    }

    fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let here = self.here();
        let Some(dir) = here.last().map(|e| e.id.clone()) else {
            return;
        };
        let provider = self.provider.clone();
        let name = "New folder";
        dialogs::name(
            "New folder",
            name,
            name.len(),
            "Create",
            window,
            cx,
            move |name, window, cx| {
                let (p, d) = (provider.clone(), dir.clone());
                let work = async move { provider::mkdir(p.as_ref(), &d, &name).await.map(drop) };
                finish(work, provider.clone(), dir.clone(), window, cx);
            },
        );
    }

    fn download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.selected_entries();
        if entries.is_empty() {
            return;
        }
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Download here".into()),
        });
        let provider = self.provider.clone();
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let _ = cx.update(|window, cx| {
                let trail = local::trail(&paths[0]);
                let path = trail.into_iter().map(|e| e.id).collect();
                let to = Target {
                    provider: crate::workspace::local(cx),
                    path,
                };
                transfers::copy(provider, entries, to, window, cx);
            });
        })
        .detach();
    }

    fn properties(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.selection();
        let (entry, trail) = match rows[..] {
            // Nothing selected: the folder itself.
            [] => match self.path.split_last() {
                Some((dir, above)) => (dir.clone(), above.to_vec()),
                None => return,
            },
            [row] => (row.entry.clone(), row.trail.to_vec()),
            _ => return,
        };
        properties::open(
            self.provider.clone(),
            self.source.clone(),
            entry,
            trail,
            window,
            cx,
        );
    }

    // Dragging out.

    /// Local paths for the dragged entries, if they are known already.
    fn staged_paths(&self) -> Option<Vec<PathBuf>> {
        let entries = self.selected_entries();
        if let Some(paths) = entries
            .iter()
            .map(|e| self.provider.local_path(e))
            .collect()
        {
            return Some(paths);
        }
        match &self.staged {
            Some((of, Staged::Ready(paths))) if *of == entries => Some(paths.clone()),
            _ => None,
        }
    }

    /// Other apps only take files that exist on this computer, so remote ones are
    /// downloaded first; the next drag then has them.
    fn stage(&mut self, tell: bool, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.selected_entries();
        if self.staged.as_ref().is_none_or(|(of, _)| *of != entries) {
            self.staged = Some((entries.clone(), Staged::Working));
            let this = cx.entity();
            let of = entries.clone();
            transfers::stage(
                self.provider.clone(),
                entries,
                window,
                cx,
                move |paths, window, cx| {
                    this.update(cx, |this, _| {
                        if let Some((current, staged)) = &mut this.staged
                            && *current == of
                        {
                            *staged = Staged::Ready(paths);
                        }
                    });
                    if tell {
                        toast("Ready: drag it out again.", window, cx);
                    }
                },
            );
        }
        if tell {
            toast(
                "Downloading first. Drag it out again when it is ready.",
                window,
                cx,
            );
        }
    }

    /// Small files are downloaded as soon as a drag starts, to be there when it leaves.
    fn drag_started(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        const SMALL: u64 = 20_000_000;
        let entries = self.selected_entries();
        let sizes = entries
            .iter()
            .map(|e| if e.is_dir() { None } else { e.size });
        let total = sizes.sum::<Option<u64>>();
        if self.staged_paths().is_none() && total.is_some_and(|t| t <= SMALL) {
            self.stage(false, window, cx);
        }
    }
}

/// Runs a change to a folder, then lists the folder again.
fn finish(
    work: impl Future<Output = anyhow::Result<()>> + Send + 'static,
    provider: Arc<dyn Provider>,
    dir: String,
    window: &mut Window,
    cx: &mut App,
) {
    let job = runtime::run(cx, work).boxed();
    window
        .spawn(cx, async move |cx| {
            let result = job.await;
            let _ = cx.update(|window, cx| match result {
                Ok(()) => changed(&provider, &dir, cx),
                Err(e) => toast_error(&e, window, cx),
            });
        })
        .detach();
}
