//! The app. `main.rs` only starts it, and `tests/window.rs` drives it without a screen.

mod browser;
mod connect;
mod connection_dialog;
mod copy_to;
mod dialogs;
mod logs;
mod open_with;
mod properties;
mod runtime;
mod settings;
mod sort;
mod terminal;
mod theme;
mod thumbnails;
mod transfers;
mod ui;
mod workspace;

use std::sync::Arc;

use drive_core::{
    net::Net,
    profile::{Keychain, Store, config_dir},
    providers::local::Local,
    transfer::clean_stage,
    watched::Watched,
};
use gpui::{
    App, Bounds, KeyBinding, Menu, MenuItem, TitlebarOptions, WindowBounds, WindowOptions, point,
    prelude::*, px, size,
};
use gpui_component::{Root, TitleBar};

use crate::{
    browser as b,
    connect::Profiles,
    runtime::Runtime,
    transfers::{Hub, Transfers},
    workspace::{self as w, LocalDisk},
};

pub use settings::Settings;
pub use workspace::Workspace;

pub fn run() {
    let app = gpui_platform::application().with_assets(gpui_kit_assets::AllAssets);
    app.run(|cx| {
        if let Err(e) = start(cx) {
            fail(&e);
        }
    });
}

/// There is no window to show it in.
fn fail(e: &anyhow::Error) -> ! {
    eprintln!("Drive cannot start: {e:#}");
    std::process::exit(1)
}

/// Everything but the window.
pub fn setup(store: Store, settings: Settings, cx: &mut App) -> anyhow::Result<()> {
    gpui_component::init(cx);
    Runtime::install(cx)?;
    cx.set_global(Profiles(Arc::new(store)));
    let disk = Arc::new(Local { trash: true });
    cx.set_global(LocalDisk(Watched::new(
        "This computer",
        disk,
        Net::direct(),
    )));
    cx.set_global(b::Clipboard::default());
    cx.set_global(settings);
    let transfers = cx.new(|_| Transfers::new());
    cx.set_global(Hub(transfers));
    theme::apply(cx);
    keys(cx);
    Ok(())
}

fn start(cx: &mut App) -> anyhow::Result<()> {
    std::thread::spawn(|| {
        clean_stage();
        thumbnails::clean();
    });
    let store = Store::open(config_dir()?.join("connections.json"), Box::new(Keychain))?;
    setup(store, Settings::load(), cx)?;
    menus(cx);
    // shortcut: only macOS is asked, once; GPUI does not tell what the other systems prefer.
    #[cfg(target_os = "macos")]
    cx.set_reduce_motion(
        objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion(),
    );
    cx.on_app_quit(|cx| {
        Settings::save(cx);
        async {}
    })
    .detach();
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
    let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(720.), px(440.))),
        // The name of the .desktop file: that is where Linux finds the icon.
        app_id: Some("drive".into()),
        titlebar: Some(TitlebarOptions {
            // Centers the 14 px buttons of macOS in the 44 px header.
            traffic_light_position: Some(point(px(15.), px(15.))),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };
    let opened = cx.open_window(options, |window, cx| {
        window.set_window_title("Drive");
        window.on_window_should_close(cx, w::may_quit);
        let workspace = cx.new(|cx| Workspace::new(window, cx));
        cx.new(|cx| Root::new(workspace, window, cx))
    });
    cx.spawn(async move |_| {
        if let Err(e) = opened.await {
            fail(&e);
        }
    })
    .detach();
    cx.on_action(|_: &w::Quit, cx| {
        let window = cx.windows().first().copied();
        let quit = window.and_then(|window| {
            window
                .update(cx, |_, window, cx| w::may_quit(window, cx))
                .ok()
        });
        if quit.unwrap_or(true) {
            cx.quit();
        }
    });
    cx.activate(true);
    Ok(())
}

/// Cmd on macOS, Ctrl elsewhere.
macro_rules! command {
    ($key:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $key)
        } else {
            concat!("ctrl-", $key)
        }
    };
}

fn keys(cx: &mut App) {
    let (here, all, shell) = (Some("Browser"), Some("Workspace"), Some("Terminal"));
    cx.bind_keys([
        KeyBinding::new(command!("q"), w::Quit, None),
        KeyBinding::new(command!("t"), w::NewTab, all),
        KeyBinding::new(command!("w"), w::CloseTab, all),
        KeyBinding::new("ctrl-tab", w::NextTab, all),
        KeyBinding::new("ctrl-shift-tab", w::PreviousTab, all),
        KeyBinding::new(command!("n"), w::NewConnection, all),
        KeyBinding::new(command!("b"), w::ToggleSidebar, all),
        KeyBinding::new(command!("j"), w::ToggleLogs, all),
        KeyBinding::new(command!("\\"), w::ToggleSplit, all),
        KeyBinding::new("f6", w::OtherPane, all),
        KeyBinding::new(command!("["), b::Back, here),
        KeyBinding::new(command!("]"), b::Forward, here),
        KeyBinding::new("alt-left", b::Back, here),
        KeyBinding::new("alt-right", b::Forward, here),
        KeyBinding::new(command!("up"), b::Up, here),
        KeyBinding::new("backspace", b::Up, here),
        KeyBinding::new(command!("down"), b::OpenSelected, here),
        KeyBinding::new("enter", b::OpenSelected, here),
        KeyBinding::new(command!("r"), b::Refresh, here),
        KeyBinding::new("f5", b::Refresh, here),
        KeyBinding::new(command!("a"), b::SelectAll, here),
        KeyBinding::new("escape", b::ClearSelection, here),
        KeyBinding::new(command!("c"), b::Copy, here),
        KeyBinding::new(command!("shift-c"), b::CopyTo, here),
        KeyBinding::new(command!("alt-c"), b::CopyPath, here),
        KeyBinding::new(command!("v"), b::Paste, here),
        KeyBinding::new(command!("backspace"), b::Delete, here),
        KeyBinding::new("delete", b::Delete, here),
        KeyBinding::new("f2", b::Rename, here),
        KeyBinding::new(command!("shift-n"), b::NewFolder, here),
        KeyBinding::new(command!("i"), b::Properties, here),
        KeyBinding::new("down", b::NextRow, here),
        KeyBinding::new("up", b::PreviousRow, here),
        KeyBinding::new("shift-down", b::ExtendNext, here),
        KeyBinding::new("shift-up", b::ExtendPrevious, here),
        KeyBinding::new("right", b::NextColumn, here),
        KeyBinding::new("left", b::PreviousColumn, here),
        KeyBinding::new("home", b::FirstRow, here),
        KeyBinding::new("end", b::LastRow, here),
        KeyBinding::new(command!("1"), b::ViewIcons, here),
        KeyBinding::new(command!("2"), b::ViewList, here),
        KeyBinding::new(command!("3"), b::ViewTree, here),
        KeyBinding::new(command!("4"), b::ViewColumns, here),
        KeyBinding::new(command!("shift-."), b::ToggleHidden, here),
        // In the terminal most keys belong to the server.
        KeyBinding::new("tab", gpui::NoAction, shell),
        KeyBinding::new("shift-tab", gpui::NoAction, shell),
        KeyBinding::new("cmd-c", b::Copy, shell),
        KeyBinding::new("cmd-v", b::Paste, shell),
        KeyBinding::new("ctrl-shift-c", b::Copy, shell),
        KeyBinding::new("ctrl-shift-v", b::Paste, shell),
        KeyBinding::new("ctrl-shift-t", w::NewTab, all),
        KeyBinding::new("ctrl-shift-w", w::CloseTab, all),
        KeyBinding::new("ctrl-q", gpui::NoAction, shell),
        KeyBinding::new("ctrl-t", gpui::NoAction, shell),
        KeyBinding::new("ctrl-w", gpui::NoAction, shell),
        KeyBinding::new("ctrl-n", gpui::NoAction, shell),
        KeyBinding::new("ctrl-b", gpui::NoAction, shell),
        KeyBinding::new("ctrl-j", gpui::NoAction, shell),
        KeyBinding::new("ctrl-\\", gpui::NoAction, shell),
        KeyBinding::new("f6", gpui::NoAction, shell),
    ]);
}

/// The menu bar of macOS.
fn menus(cx: &mut App) {
    cx.set_menus([
        Menu::new("Drive").items([MenuItem::action("Quit Drive", w::Quit)]),
        Menu::new("File").items([
            MenuItem::action("New tab", w::NewTab),
            MenuItem::action("New folder", b::NewFolder),
            MenuItem::action("New connection…", w::NewConnection),
            MenuItem::separator(),
            MenuItem::action("Open", b::OpenSelected),
            MenuItem::action("Rename", b::Rename),
            MenuItem::action("Properties", b::Properties),
            MenuItem::action("Delete", b::Delete),
            MenuItem::separator(),
            MenuItem::action("Close tab", w::CloseTab),
        ]),
        Menu::new("Edit").items([
            MenuItem::action("Copy", b::Copy),
            MenuItem::action("Copy to…", b::CopyTo),
            MenuItem::action("Copy path", b::CopyPath),
            MenuItem::action("Paste", b::Paste),
            MenuItem::action("Select all", b::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Icons", b::ViewIcons),
            MenuItem::action("List", b::ViewList),
            MenuItem::action("Tree", b::ViewTree),
            MenuItem::action("Columns", b::ViewColumns),
            MenuItem::separator(),
            MenuItem::action("Show or hide hidden files", b::ToggleHidden),
            MenuItem::action("Refresh", b::Refresh),
            MenuItem::separator(),
            MenuItem::action("Split or join", w::ToggleSplit),
            MenuItem::action("Other side", w::OtherPane),
            MenuItem::action("Show or hide sidebar", w::ToggleSidebar),
            MenuItem::action("Show or hide logs", w::ToggleLogs),
        ]),
    ]);
}
