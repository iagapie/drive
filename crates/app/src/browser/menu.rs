//! The right-click menu.

use gpui::{Context, Entity, Window};
use gpui_component::menu::{PopupMenu, PopupMenuItem};

use super::{Browser, BrowserEvent};
use crate::{open_with, settings::Settings, ui::menu_icon as icon, workspace::LOCAL};

pub fn build(
    browser: &Entity<Browser>,
    menu: PopupMenu,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let b = browser.read(cx);
    let entries = b.selected_entries();
    let (local, shell) = (b.source.id == LOCAL, b.provider.has_shell());
    let item = |label: &'static str,
                image: &str,
                run: fn(&mut Browser, &mut Window, &mut Context<Browser>)| {
        let browser = browser.clone();
        PopupMenuItem::new(label)
            .icon(icon(image))
            .on_click(move |_, window, cx| browser.update(cx, |b, cx| run(b, window, cx)))
    };
    let can_paste = Browser::can_paste(cx);
    let paste = item("Paste", "clipboard-paste", Browser::paste).disabled(!can_paste);
    let new_folder = item("New folder", "folder-plus", Browser::new_folder);
    let copy_path = item(
        if entries.len() > 1 {
            "Copy paths"
        } else {
            "Copy path"
        },
        "clipboard-copy",
        |b, _, cx| b.copy_path(cx),
    );
    let info = item("Properties", "info", Browser::properties);
    let mut menu = menu.min_w(gpui::px(200.));
    if entries.is_empty() {
        menu = menu
            .item(new_folder)
            .item(paste)
            .item(copy_path)
            .separator();
        if shell {
            menu = menu.item(item("Open terminal", "terminal", |_, _, cx| {
                cx.emit(BrowserEvent::OpenTerminal)
            }));
        }
        if !local {
            let on = cx.global::<Settings>().thumbnails;
            let item = PopupMenuItem::new("Thumbnails from servers").checked(on);
            menu = menu.item(item.on_click(move |_, _, cx| {
                Settings::change(cx, |s| s.thumbnails = !on);
            }));
        }
        return menu
            .item(item("Refresh", "refresh-cw", |b, _, cx| b.refresh(cx)))
            .separator()
            .item(info);
    }
    let one = entries.len() == 1;
    let folders = entries.iter().filter(|e| e.is_dir()).count();
    if folders == 0 || entries.len() == 1 {
        menu = menu.item(item(
            "Open",
            if folders > 0 {
                "folder-open"
            } else {
                "external-link"
            },
            Browser::open,
        ));
    }
    if folders == entries.len() {
        menu = menu.item(item("Open in new tab", "panel-top", |b, _, cx| {
            for row in b.selection() {
                let mut trail = row.trail.to_vec();
                trail.push(row.entry.clone());
                cx.emit(BrowserEvent::OpenTab(trail));
            }
        }));
    }
    if folders == 0 {
        let name = b.provider.download_name(&entries[0]);
        let browser = browser.clone();
        menu = menu.submenu_with_icon(
            Some(icon("app-window")),
            "Open with",
            window,
            cx,
            move |menu, _, _| {
                let mut menu = menu.scrollable(true).max_h(gpui::px(420.));
                for app in open_with::applications(&name) {
                    let (browser, entries) = (browser.clone(), entries.clone());
                    menu = menu.item(PopupMenuItem::new(app.name.clone()).on_click(
                        move |_, window, cx| {
                            browser.update(cx, |b, cx| {
                                b.open_files(entries.clone(), Some(app.clone()), window, cx)
                            });
                        },
                    ));
                }
                menu
            },
        );
    }
    menu = menu
        .separator()
        .item(item("Copy", "copy", |b, _, cx| b.copy(cx)))
        .item(item("Copy to…", "copy-plus", |_, _, cx| {
            cx.emit(BrowserEvent::CopyTo)
        }))
        .item(copy_path)
        .item(paste)
        .item(item("Rename", "pencil", Browser::rename).disabled(!one))
        .item(new_folder);
    if !local {
        menu = menu.item(item("Download to…", "download", Browser::download));
    }
    menu.separator()
        .item(item("Delete", "trash", Browser::delete).danger())
        .separator()
        .item(info.disabled(!one))
}
