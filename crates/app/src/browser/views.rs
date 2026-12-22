use std::rc::Rc;

use drive_core::Entry;
use gpui::{
    AnyElement, App, Context, Div, Entity, ExternalDragPayload, ExternalPaths, FileDragPaths,
    IntoElement, MouseButton, Render, SharedString, Stateful, Window, canvas, div, img, prelude::*,
    px, uniform_list,
};
use gpui_component::{
    menu::ContextMenuExt,
    scroll::{ScrollableElement, Scrollbar, ScrollbarMode},
};

use super::*;
use crate::{
    theme::{Colors, Palette},
    thumbnails::{HEIGHT, WIDTH},
    ui::{self, entry_icon, human_size, human_time, icon, icon_button, kind_text, mode_text},
};

/// The width of one icon with its name, and of one column.
const CELL: f32 = 112.;
const COLUMN: f32 = 240.;
const ROW: f32 = 28.;
/// The least a table leaves for names before it scrolls to the side.
const NAME: f32 = 200.;

/// What follows the pointer during a drag.
struct Ghost {
    text: SharedString,
    offset: gpui::Point<gpui::Pixels>,
}

impl Render for Ghost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors();
        div()
            .pl(self.offset.x + px(12.))
            .pt(self.offset.y + px(8.))
            .child(
                div()
                    .px_2p5()
                    .py_1()
                    .max_w(px(260.))
                    .truncate()
                    .rounded(px(8.))
                    .bg(p.accent)
                    .text_color(p.accent_fg)
                    .text_size(px(12.))
                    .shadow_md()
                    .child(self.text.clone()),
            )
    }
}

impl Browser {
    /// Everything a row does under the mouse, whatever it looks like.
    fn interactive(&self, el: Stateful<Div>, row: &Row, cx: &mut Context<Self>) -> Stateful<Div> {
        let id: Rc<str> = row.entry.id.as_str().into();
        let p = cx.colors().clone();
        let el = el
            .on_mouse_down(MouseButton::Left, {
                let (id, trail) = (id.clone(), row.trail.clone());
                cx.listener(move |this, e: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.focus_column(&trail, cx);
                    this.press(&id, e.modifiers, cx);
                    cx.stop_propagation();
                })
            })
            .on_mouse_down(MouseButton::Right, {
                let (id, trail) = (id.clone(), row.trail.clone());
                cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    this.focus_column(&trail, cx);
                    if !this.selected.contains(&*id) {
                        this.select_only(&id, cx);
                    }
                    this.right_on_row = true;
                })
            })
            .on_click(cx.listener(move |this, e, window, cx| this.click(&id, e, window, cx)))
            .on_drag(Dragged(cx.entity()), |dragged, offset, window, cx| {
                let browser = dragged.0.clone();
                browser.update(cx, |b, cx| b.drag_started(window, cx));
                let text = transfers::describe(&browser.read(cx).selected_entries());
                cx.new(|_| Ghost {
                    text: text.into(),
                    offset,
                })
            })
            .external_drag_payload::<Dragged>(|dragged, window, cx| {
                dragged.0.update(cx, |b, cx| {
                    let Some(paths) = b.staged_paths() else {
                        b.stage(true, window, cx);
                        return None;
                    };
                    let paths = paths.into_iter().map(|p| {
                        let folder = p.is_dir();
                        (p, folder)
                    });
                    Some(ExternalDragPayload::Files(FileDragPaths::new(paths)))
                })
            });
        if row.entry.is_dir() {
            drop_target(el, Some(row.clone()), &p, cx)
        } else {
            el
        }
    }

    fn name(&self, e: &Entry, selected: bool, cx: &App) -> Div {
        let (image, color) = entry_icon(e, cx);
        let p = cx.colors();
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(icon(image).size(px(16.)).text_color(color))
            .child(
                div()
                    .truncate()
                    .text_color(if selected { p.fg } else { p.fg.opacity(0.92) })
                    .child(e.name.clone()),
            )
    }

    /// The pill a selected row sits on.
    fn pill(&self, el: Stateful<Div>, selected: bool, p: &Palette) -> Stateful<Div> {
        let hover = p.hover;
        el.rounded(px(8.))
            .border_1()
            .border_color(if selected {
                p.accent.opacity(0.35)
            } else {
                gpui::transparent_black()
            })
            .when(selected, |b| b.bg(p.accent_soft))
            .when(!selected, |b| b.hover(move |s| s.bg(hover)))
    }

    /// The icon of a file, or its picture.
    fn preview(&mut self, e: &Entry, cx: &mut Context<Self>) -> AnyElement {
        let (image, color) = entry_icon(e, cx);
        let p = cx.colors().clone();
        let picture = self.picture(e, cx);
        let content = if let Some(Picture::Ready(picture)) = picture {
            let size = picture.size(0).map(|side| i32::from(side) as f32);
            let fit = (WIDTH / size.width).min(HEIGHT / size.height).min(1.);
            img(picture.clone())
                .w(px(size.width * fit))
                .h(px(size.height * fit))
                .rounded(px(4.))
                .into_any_element()
        } else {
            let busy = matches!(picture, Some(Picture::Waiting | Picture::Loading { .. }));
            div()
                .relative()
                .child(icon(image).size(px(48.)).text_color(color))
                .when(busy, |b| {
                    let spinner = ui::spinner().size(px(14.)).text_color(p.accent);
                    b.child(
                        div()
                            .absolute()
                            .right(px(-2.))
                            .bottom(px(-2.))
                            .p_0p5()
                            .rounded_full()
                            .bg(p.float)
                            .child(spinner),
                    )
                })
                .into_any_element()
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .h(px(HEIGHT))
            .child(content)
            .into_any_element()
    }

    fn icons(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.tidy_pictures(cx);
        self.across = (((self.width - 24.) / CELL) as usize).max(1);
        let (across, rows) = (self.across, self.rows.clone());
        uniform_list("icons", rows.len().div_ceil(across), {
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let p = cx.colors().clone();
                range
                    .map(|line| {
                        let from = line * across;
                        let cells = rows[from..(from + across).min(rows.len())]
                            .iter()
                            .enumerate();
                        div().flex().px_3().children(cells.map(|(i, row)| {
                            let selected = this.selected.contains(&row.entry.id);
                            let preview = this.preview(&row.entry, cx);
                            let cell = div()
                                .id(from + i)
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_1p5()
                                .w(px(CELL - 8.))
                                .h(px(118.))
                                .m_1()
                                .px_1p5()
                                .pt_2()
                                .child(preview)
                                .child(
                                    div()
                                        .w_full()
                                        .text_center()
                                        .text_size(px(12.))
                                        .line_height(px(15.))
                                        .line_clamp(2)
                                        .child(row.entry.name.clone()),
                                );
                            this.interactive(this.pill(cell, selected, &p), row, cx)
                        }))
                    })
                    .collect::<Vec<_>>()
            })
        })
        .track_scroll(&self.scroll)
        .size_full()
        .into_any_element()
    }

    /// The list and the tree: a header to sort by, and a line for every row.
    fn table(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = cx.colors().clone();
        let (rows, tree) = (self.rows.clone(), self.view == View::Tree);
        let modes = rows.iter().any(|r| r.entry.mode.is_some());
        // The columns, the gaps between them, and the space at the sides.
        let least =
            NAME + if modes {
                400. + 5. * 12.
            } else {
                310. + 4. * 12.
            } + 20.;
        let narrow = self.width < least;
        let head = |label: &'static str, key: Key, cx: &mut Context<Self>| {
            let on = self.sort.key == key;
            let arrow = if self.sort.descending {
                "chevron-down"
            } else {
                "chevron-up"
            };
            div()
                .id(label)
                .flex()
                .items_center()
                .gap_1()
                .text_color(if on { p.fg } else { p.muted })
                .child(label)
                .when(on, |b| {
                    b.child(icon(arrow).size(px(12.)).text_color(p.accent))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.set_sort(key, cx)))
        };
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(30.))
            .mx_2()
            .px_2()
            .gap_3()
            .text_size(px(12.))
            .border_b_1()
            .border_color(p.line)
            .child(head("Name", Key::Name, cx).flex_1().min_w_0())
            .child(head("Modified", Key::Modified, cx).w(px(130.)))
            .child(head("Size", Key::Size, cx).w(px(80.)).justify_end())
            .child(head("Kind", Key::Kind, cx).w(px(100.)))
            .when(modes, |b| {
                b.child(div().w(px(90.)).text_color(p.muted).child("Permissions"))
            });
        let list = uniform_list("rows", rows.len(), {
            let rows = rows.clone();
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let p = cx.colors().clone();
                range
                    .map(|i| {
                        let row = &rows[i];
                        let e = &row.entry;
                        let selected = this.selected.contains(&e.id);
                        let cell = |width, text: String| {
                            div()
                                .w(px(width))
                                .flex_none()
                                .truncate()
                                .text_color(p.muted)
                                .child(text)
                        };
                        let line = div()
                            .id(i)
                            .flex()
                            .items_center()
                            .h(px(ROW))
                            .px_2()
                            .gap_3()
                            .text_size(px(12.))
                            .child(
                                this.name(e, selected, cx)
                                    .text_size(px(13.))
                                    .when(tree, |b| {
                                        // The arrow goes before the icon.
                                        let arrow = this.arrow(row, i, cx);
                                        div()
                                            .flex()
                                            .flex_1()
                                            .min_w_0()
                                            .items_center()
                                            .pl(px(16. * row.depth as f32))
                                            .child(arrow)
                                            .child(b)
                                    }),
                            )
                            .child(cell(130., e.modified.map(human_time).unwrap_or_default()))
                            .child(
                                cell(80., e.size.map(human_size).unwrap_or_default()).text_right(),
                            )
                            .child(cell(100., kind_text(e)))
                            .when(modes, |b| {
                                let mode = e.mode.map(mode_text).unwrap_or_default();
                                let mono = gpui_component::ActiveTheme::theme(&**cx)
                                    .mono_font_family
                                    .clone();
                                b.child(cell(90., mode).font_family(mono).text_size(px(11.)))
                            });
                        line_box(this.interactive(this.pill(line, selected, &p), row, cx))
                    })
                    .collect::<Vec<_>>()
            })
        })
        .track_scroll(&self.scroll)
        .flex_1()
        .pt_1()
        .pb(px(if narrow { 14. } else { 4. }));
        let table = div()
            .flex()
            .flex_col()
            .size_full()
            .min_w(px(least))
            .child(header)
            .child(list);
        sideways("table", &self.table_scroll)
            .child(table)
            .into_any_element()
    }

    fn arrow(&self, row: &Row, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = cx.colors().clone();
        let space = div().flex_none().size(px(18.)).mr_0p5();
        if !row.entry.is_dir() {
            return space.into_any_element();
        }
        let id = row.entry.id.clone();
        let open = self.expanded.contains(&id);
        let busy = open && self.folders.get(&id).is_some_and(|f| !f.ready);
        let image = match (busy, open) {
            (true, _) => ui::spinner(),
            (_, true) => icon("chevron-down"),
            _ => icon("chevron-right"),
        };
        space
            .id(("arrow", i))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.))
            .hover(|s| s.bg(p.active))
            .child(image.size(px(13.)).text_color(p.muted))
            // The row itself must not see this press.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle(&id, cx)
            }))
            .into_any_element()
    }

    fn columns(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = cx.colors().clone();
        let here = self.here();
        let columns = (0..here.len()).map(|depth| {
            let trail: Trail = Rc::new(here[..=depth].to_vec());
            let id = &here[depth].id;
            // The folder that leads to the next column.
            let next = here.get(depth + 1).map(|e| e.id.clone());
            let current = *id == self.current();
            let rows: Rc<Vec<Row>> = if current {
                self.rows.clone()
            } else {
                let entries = self.folders.get(id).map_or(&[][..], |f| &f.entries);
                let row = |e: &Entry| Row {
                    entry: e.clone(),
                    trail: trail.clone(),
                    depth: 0,
                };
                Rc::new(self.visible(entries).map(row).collect())
            };
            let state = self.state(id, rows.is_empty(), cx);
            let list = uniform_list(("column", depth), rows.len(), {
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    let p = cx.colors().clone();
                    range
                        .map(|i| {
                            let row = &rows[i];
                            let on = match current {
                                true => this.selected.contains(&row.entry.id),
                                false => next.as_ref() == Some(&row.entry.id),
                            };
                            let line = div()
                                .id(i)
                                .flex()
                                .items_center()
                                .h(px(ROW))
                                .px_2()
                                .child(this.name(&row.entry, on, cx))
                                .when(row.entry.is_dir(), |b| {
                                    b.child(icon("chevron-right").size(px(12.)).text_color(p.faint))
                                });
                            line_box(this.interactive(this.pill(line, on, &p), row, cx))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .size_full()
            .py_1()
            .when(current, |l| l.track_scroll(&self.scroll));
            div()
                .relative()
                .flex_none()
                .w(px(COLUMN))
                .h_full()
                .border_r_1()
                .border_color(p.line)
                .child(list)
                .children(state)
        });
        sideways("columns", &self.columns_scroll)
            .flex()
            .children(columns.collect::<Vec<_>>())
            .into_any_element()
    }

    /// What a folder says when it has nothing to show.
    fn state(&self, id: &str, empty: bool, cx: &App) -> Option<AnyElement> {
        let p = cx.colors();
        let folder = self.folders.get(id)?;
        let (image, text, color) = match (&folder.error, folder.ready) {
            (Some(error), _) => (icon("triangle-alert"), error.clone(), p.danger),
            _ if !empty => return None,
            (None, false) => (ui::spinner(), "Loading…".into(), p.accent),
            (None, true) => (icon("folder-open"), "This folder is empty".into(), p.faint),
        };
        let content = div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .p_4()
            .text_center()
            .text_color(p.muted)
            .child(image.size(px(26.)).text_color(color))
            .child(div().max_w(px(420.)).child(text));
        Some(content.into_any_element())
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = cx.colors().clone();
        let here = self.here();
        let last = here.len().saturating_sub(1);
        // The path may take what the arrows leave, and the buttons unless they are below. When it
        // is too long, the folders at its start give way to those near the current one.
        let room = self.width - 115.;
        let room = if room < 422. { room } else { room - 282. };
        let skip = here.len().saturating_sub(((room / 48.) as usize).max(2));
        let crumbs = here.iter().enumerate().skip(skip).flat_map(|(i, e)| {
            let trail = here[..=i].to_vec();
            let row = Row {
                entry: e.clone(),
                trail: Rc::new(here[..i].to_vec()),
                depth: 0,
            };
            let name: SharedString = match i == skip && i > 0 {
                true => "…".into(),
                false => e.name.clone().into(),
            };
            let crumb = div()
                .id(("crumb", i))
                // The current folder keeps its name longest.
                .flex_shrink(if i == last { 0. } else { 1. })
                .min_w(px(20.))
                .max_w(px(220.))
                .px_1p5()
                .py_0p5()
                .rounded(px(6.))
                .truncate()
                .text_color(if i == last { p.fg } else { p.muted })
                .when(i == last, |b| b.font_weight(gpui::FontWeight::MEDIUM))
                .hover(|s| s.bg(p.hover))
                .child(name)
                .on_click(cx.listener(move |this, _, _, cx| this.go(trail.clone(), cx)));
            let crumb = drop_target(crumb, Some(row), &p, cx).into_any_element();
            let arrow = icon("chevron-right").size(px(12.)).text_color(p.faint);
            (i > skip)
                .then(|| arrow.into_any_element())
                .into_iter()
                .chain([crumb])
        });
        let crumbs: Vec<_> = crumbs.collect();
        let this = cx.entity();
        div()
            .flex()
            .flex_none()
            // In a narrow pane, the buttons on the right go below the path.
            .flex_wrap()
            .items_center()
            .gap_1()
            .min_h(px(44.))
            .py_1()
            .px_2()
            .border_b_1()
            .border_color(p.line)
            .child(
                icon_button("back", "chevron-left", "Back", !self.back.is_empty(), cx)
                    .on_click(cx.listener(|this, _, _, cx| this.step(false, cx))),
            )
            .child(
                icon_button(
                    "forward",
                    "chevron-right",
                    "Forward",
                    !self.forward.is_empty(),
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| this.step(true, cx))),
            )
            .child(
                icon_button(
                    "up",
                    "arrow-up",
                    "Enclosing folder",
                    self.path.len() > 1,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| this.up(cx))),
            )
            .child(ui::separator(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w(px(140.))
                    .overflow_hidden()
                    .items_center()
                    .gap_0p5()
                    .children(crumbs),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .ml_auto()
                    .child(
                        icon_button("new-folder", "folder-plus", "New folder", true, cx).on_click(
                            cx.listener(|this, _, window, cx| this.new_folder(window, cx)),
                        ),
                    )
                    .child(
                        icon_button("refresh", "refresh-cw", "Refresh", true, cx)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .child(
                        icon_button(
                            "hidden",
                            if self.hidden { "eye" } else { "eye-off" },
                            if self.hidden {
                                "Hide hidden files"
                            } else {
                                "Show hidden files"
                            },
                            true,
                            cx,
                        )
                        .when(self.hidden, |b| b.bg(p.active))
                        .on_click(|_, _, cx| toggle_hidden(cx)),
                    )
                    .child(self.sort_button(cx))
                    .child(ui::separator(cx))
                    .child(ui::segmented(
                        "view",
                        &[
                            (View::Icons, "layout-grid", "Icons"),
                            (View::List, "list", "List"),
                            (View::Tree, "list-tree", "Tree"),
                            (View::Columns, "columns-3", "Columns"),
                        ],
                        self.view,
                        cx,
                        move |view, _, _, cx| this.update(cx, |b, cx| b.set_view(view, cx)),
                    )),
            )
    }

    fn sort_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        use gpui_component::{
            Sizable,
            button::{Button, ButtonVariants},
            menu::{DropdownMenu, PopupMenuItem},
        };
        let (this, sort) = (cx.entity(), self.sort);
        Button::new("sort")
            .ghost()
            .small()
            .icon(gpui_component::Icon::empty().path("icons/arrow-up-down.svg"))
            .tooltip("Sort by")
            .dropdown_menu(move |menu, _, _| {
                let keys = [
                    ("Name", Key::Name),
                    ("Modified", Key::Modified),
                    ("Size", Key::Size),
                    ("Kind", Key::Kind),
                ];
                keys.into_iter().fold(menu, |menu, (label, key)| {
                    let (this, on) = (this.clone(), sort.key == key);
                    let label = match (on, sort.descending) {
                        (false, _) => label.to_string(),
                        (true, false) => format!("{label}  ↑"),
                        (true, true) => format!("{label}  ↓"),
                    };
                    menu.item(
                        PopupMenuItem::new(label)
                            .checked(on)
                            .on_click(move |_, _, cx| this.update(cx, |b, cx| b.set_sort(key, cx))),
                    )
                })
            })
    }

    /// What the bar at the bottom of the window says about the folder.
    pub fn summary(&self) -> String {
        if self.folders.get(self.current()).is_some_and(|f| !f.ready) {
            return "Loading…".into();
        }
        let count = self.rows.len();
        let mut text = format!("{count} item{}", if count == 1 { "" } else { "s" });
        let selected = self.selection();
        if !selected.is_empty() {
            text += &format!(" · {} selected", selected.len());
            let size: u64 = selected.iter().filter_map(|r| r.entry.size).sum();
            if size > 0 {
                text += &format!(" · {}", human_size(size));
            }
        }
        // A folder that is on screen but could not be listed again yet.
        if self.is_loading() {
            text += " · Refreshing…";
        }
        text
    }

    /// Whether the server is asked for the folder right now.
    pub fn is_loading(&self) -> bool {
        let folder = self.folders.get(self.current());
        folder.is_some_and(|f| f.loading.is_some())
    }
}

fn toggle_hidden(cx: &mut App) {
    Settings::change(cx, |s| s.hidden_files = !s.hidden_files)
}

/// Takes files dragged from this app or another one: into a folder, or into the current
/// folder when `row` is empty.
pub fn drop_target(
    el: Stateful<Div>,
    row: Option<Row>,
    p: &Palette,
    cx: &mut Context<Browser>,
) -> Stateful<Div> {
    let (soft, line) = (p.accent_soft, p.accent);
    // The whole view only gets a border: a folder in it may be the target.
    let folder = row.is_some();
    let style = move |s: gpui::StyleRefinement| {
        let s = s.border_color(line);
        if folder { s.bg(soft) } else { s }
    };
    let into = row.clone();
    el.drag_over::<Dragged>(move |s, _, _, _| style(s))
        .drag_over::<ExternalPaths>(move |s, _, _, _| style(s))
        .on_drop(cx.listener(move |this, dragged: &Dragged, window, cx| {
            cx.stop_propagation();
            let (from, rows) = if dragged.0 == cx.entity() {
                (
                    this.provider.clone(),
                    this.selection().into_iter().cloned().collect(),
                )
            } else {
                dropped(&dragged.0, cx)
            };
            this.drop_here(from, rows, row.as_ref(), window, cx);
        }))
        .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
            cx.stop_propagation();
            let mut to = this.path.to_vec();
            if let Some(row) = &into {
                to = row.trail.to_vec();
                to.push(row.entry.clone());
            }
            this.add_files(paths.paths(), &to, window, cx);
        }))
}

/// What another tab drags.
pub fn dropped(from: &Entity<Browser>, cx: &App) -> (Arc<dyn Provider>, Vec<Row>) {
    let b = from.read(cx);
    (
        b.provider.clone(),
        b.selection().into_iter().cloned().collect(),
    )
}

impl Render for Browser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.colors().clone();
        let content = match self.view {
            View::Icons => self.icons(cx),
            View::List | View::Tree => self.table(cx),
            View::Columns => self.columns(cx),
        };
        let state = match self.view {
            View::Columns => None,
            _ => self.state(self.current(), self.rows.is_empty(), cx),
        };
        let aside = match self.view {
            View::Icons => None,
            View::List | View::Tree => Some(&self.table_scroll),
            View::Columns => Some(&self.columns_scroll),
        };
        let this = cx.entity();
        // The first drawing does not know the width yet, and draws again.
        let measure = canvas(
            {
                let this = this.downgrade();
                move |bounds, window, cx| {
                    let width = f32::from(bounds.size.width);
                    if this.read_with(cx, |b, _| b.width == width).unwrap_or(true) {
                        return;
                    }
                    window.defer(cx, move |_, cx| {
                        let _ = this.update(cx, |b, cx| {
                            b.width = width;
                            cx.notify();
                        });
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let pane = div()
            .id("pane")
            .relative()
            .flex_1()
            .min_h_0()
            .border_1()
            .border_color(gpui::transparent_black())
            .child(content)
            .children(state)
            .child(measure)
            .when(self.view != View::Columns, |b| {
                b.vertical_scrollbar(&self.scroll)
            })
            .when_some(aside, |b, handle| {
                // Always there when something is cut off: nothing else would tell.
                b.child(
                    div()
                        .absolute()
                        .inset_0()
                        .child(Scrollbar::horizontal(handle).mode(ScrollbarMode::Always)),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    this.selected.clear();
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    // A row under the pointer has already said what is selected.
                    if !std::mem::take(&mut this.right_on_row) {
                        this.selected.clear();
                        cx.notify();
                    }
                }),
            );
        let pane = drop_target(pane, None, &p, cx)
            .context_menu(move |menu, window, cx| menu::build(&this, menu, window, cx));
        div()
            .key_context("Browser")
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .size_full()
            .on_action(cx.listener(|b, _: &Back, _, cx| b.step(false, cx)))
            .on_action(cx.listener(|b, _: &Forward, _, cx| b.step(true, cx)))
            .on_action(cx.listener(|b, _: &Up, _, cx| b.up(cx)))
            .on_action(cx.listener(|b, _: &Refresh, _, cx| b.refresh(cx)))
            .on_action(cx.listener(|b, _: &OpenSelected, window, cx| b.open(window, cx)))
            .on_action(cx.listener(|b, _: &Copy, _, cx| b.copy(cx)))
            .on_action(cx.listener(|_, _: &CopyTo, _, cx| cx.emit(BrowserEvent::CopyTo)))
            .on_action(cx.listener(|b, _: &CopyPath, _, cx| b.copy_path(cx)))
            .on_action(cx.listener(|b, _: &Paste, window, cx| b.paste(window, cx)))
            .on_action(cx.listener(|b, _: &Delete, window, cx| b.delete(window, cx)))
            .on_action(cx.listener(|b, _: &Rename, window, cx| b.rename(window, cx)))
            .on_action(cx.listener(|b, _: &NewFolder, window, cx| b.new_folder(window, cx)))
            .on_action(cx.listener(|b, _: &Properties, window, cx| b.properties(window, cx)))
            .on_action(cx.listener(|b, _: &SelectAll, _, cx| {
                b.selected = b.rows.iter().map(|r| r.entry.id.clone()).collect();
                cx.notify();
            }))
            .on_action(cx.listener(|b, _: &ClearSelection, _, cx| {
                b.selected.clear();
                cx.notify();
            }))
            .on_action(cx.listener(|b, _: &NextRow, _, cx| b.move_cursor(b.line(), false, cx)))
            .on_action(cx.listener(|b, _: &PreviousRow, _, cx| b.move_cursor(-b.line(), false, cx)))
            .on_action(cx.listener(|b, _: &ExtendNext, _, cx| b.move_cursor(b.line(), true, cx)))
            .on_action(
                cx.listener(|b, _: &ExtendPrevious, _, cx| b.move_cursor(-b.line(), true, cx)),
            )
            .on_action(cx.listener(|b, _: &NextColumn, _, cx| b.move_sideways(true, cx)))
            .on_action(cx.listener(|b, _: &PreviousColumn, _, cx| b.move_sideways(false, cx)))
            .on_action(cx.listener(|b, _: &FirstRow, _, cx| b.move_cursor(isize::MIN, false, cx)))
            .on_action(cx.listener(|b, _: &LastRow, _, cx| b.move_cursor(isize::MAX, false, cx)))
            .on_action(cx.listener(|b, _: &ViewIcons, _, cx| b.set_view(View::Icons, cx)))
            .on_action(cx.listener(|b, _: &ViewList, _, cx| b.set_view(View::List, cx)))
            .on_action(cx.listener(|b, _: &ViewTree, _, cx| b.set_view(View::Tree, cx)))
            .on_action(cx.listener(|b, _: &ViewColumns, _, cx| b.set_view(View::Columns, cx)))
            .on_action(cx.listener(|_, _: &ToggleHidden, _, cx| toggle_hidden(cx)))
            .child(self.toolbar(cx))
            .child(pane)
    }
}

/// Scrolls to the side only: the wheel up and down belongs to the lists inside.
fn sideways(id: &'static str, handle: &ScrollHandle) -> Stateful<Div> {
    div()
        .id(id)
        .size_full()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .track_scroll(handle)
}

/// The space beside a line. Lists give their lines a width, but no margins.
fn line_box(line: impl IntoElement) -> Div {
    div().w_full().px_2().child(line)
}
