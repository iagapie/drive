//! Drives the real window without a screen.
//!
//! It has no test harness: macOS only allows windows on the main thread.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::Result;
use drive_app::{Settings, Workspace};
use drive_core::profile::{Secrets, Store};
use gpui::{
    AnyWindowHandle, ExternalPaths, FileDropEvent, HeadlessAppContext, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection, PlatformInput,
    ScrollDelta, ScrollEvent, point, prelude::*, px, size,
};
use gpui_component::Root;

struct Memory(std::sync::Mutex<BTreeMap<String, BTreeMap<String, String>>>);

impl Secrets for Memory {
    fn load(&self, id: &str) -> Result<BTreeMap<String, String>> {
        Ok(self.0.lock().unwrap().get(id).cloned().unwrap_or_default())
    }
    fn save(&self, id: &str, values: &BTreeMap<String, String>) -> Result<()> {
        self.0.lock().unwrap().insert(id.into(), values.clone());
        Ok(())
    }
    fn delete(&self, id: &str) -> Result<()> {
        self.0.lock().unwrap().remove(id);
        Ok(())
    }
}

const OS: gpui::OperatingSystem = if cfg!(target_os = "macos") {
    gpui::OperatingSystem::Mac
} else {
    gpui::OperatingSystem::Linux
};
const TITLE_BAR: f32 = 34.;
const BACK: MouseButton = MouseButton::Navigate(NavigationDirection::Back);
const FORWARD: MouseButton = MouseButton::Navigate(NavigationDirection::Forward);

struct Driver {
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
}

impl Driver {
    fn new(settings: Settings, pictures: bool) -> Self {
        let text = gpui_platform::bench_text_system();
        let assets = Arc::new(gpui_kit_assets::AllAssets);
        let mut cx = HeadlessAppContext::with_platform(text, assets, move || {
            if pictures {
                gpui_platform::current_headless_renderer()
            } else {
                Ok(None)
            }
        });
        cx.allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let secrets = Box::new(Memory(Default::default()));
        let store = Store::open(dir.path().join("connections.json"), secrets).unwrap();
        // Kept until the process ends.
        std::mem::forget(dir);
        cx.update(|cx| drive_app::setup(store, settings, cx))
            .unwrap();
        let window = cx
            .open_window(size(px(1180.), px(760.)), |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(window, cx));
                cx.new(|cx| Root::new(workspace, window, cx))
            })
            .unwrap()
            .into();
        let mut this = Self { cx, window };
        this.wait(400);
        this
    }

    /// Lets the providers' threads and the interface work for a while.
    fn wait(&mut self, ms: u64) {
        for _ in 0..ms / 20 {
            std::thread::sleep(Duration::from_millis(20));
            self.cx.advance_clock(Duration::from_millis(20));
            self.cx.run_until_parked();
            self.cx
                .update_window(self.window, |_, window, cx| {
                    window.simulate_next_frame(cx);
                    window.draw(cx).clear(cx);
                })
                .unwrap();
        }
    }

    fn event(&mut self, event: PlatformInput) {
        self.cx
            .update_window(self.window, |_, window, cx| {
                window.dispatch_event(event, cx);
            })
            .unwrap();
        self.wait(40);
    }

    fn key(&mut self, key: &str) {
        for key in key.split(' ') {
            let key = Keystroke::parse_with_os(key, OS).unwrap();
            self.cx
                .update_window(self.window, |_, window, cx| {
                    window.dispatch_keystroke(key, cx)
                })
                .unwrap();
            self.wait(40);
        }
    }

    fn moved(&mut self, x: f32, y: f32, pressed: Option<MouseButton>) {
        let position = point(px(x), px(y));
        self.event(PlatformInput::MouseMove(MouseMoveEvent {
            position,
            pressed_button: pressed,
            modifiers: Modifiers::none(),
        }));
    }

    fn down(
        &mut self,
        x: f32,
        y: f32,
        button: MouseButton,
        click_count: usize,
        modifiers: Modifiers,
    ) {
        let position = point(px(x), px(y));
        self.event(PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers,
            click_count,
            first_mouse: false,
        }));
    }

    fn up(
        &mut self,
        x: f32,
        y: f32,
        button: MouseButton,
        click_count: usize,
        modifiers: Modifiers,
    ) {
        let position = point(px(x), px(y));
        self.event(PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers,
            click_count,
        }));
    }

    fn click(&mut self, x: f32, y: f32, button: MouseButton, count: usize, modifiers: Modifiers) {
        self.moved(x, y, None);
        for n in 1..=count {
            self.down(x, y, button, n, modifiers);
            self.up(x, y, button, n, modifiers);
        }
    }

    fn wheel(&mut self, x: f32, y: f32, dx: f32, dy: f32) {
        self.moved(x, y, None);
        self.event(PlatformInput::Scroll(ScrollEvent {
            position: point(px(x), px(y)),
            delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
            ..Default::default()
        }));
    }

    /// Takes a picture half way when it gets a path.
    fn drag(&mut self, x: f32, y: f32, to_x: f32, to_y: f32, picture: Option<&str>) {
        let none = Modifiers::none();
        self.moved(x, y, None);
        self.down(x, y, MouseButton::Left, 1, none);
        self.moved(x + 10., y + 10., Some(MouseButton::Left));
        self.moved(to_x, to_y, Some(MouseButton::Left));
        if let Some(path) = picture {
            self.shot(path, 300);
        }
        self.up(to_x, to_y, MouseButton::Left, 1, none);
    }

    fn shot(&mut self, path: &str, wait: u64) {
        self.wait(wait);
        self.cx
            .capture_screenshot(self.window)
            .unwrap()
            .save(path)
            .unwrap();
    }
}

/// With `DRIVE_SCRIPT=script.txt cargo test -p drive --test window` it plays a script instead,
/// for looking at the interface where there is no screen to look at.
fn main() {
    if let Ok(script) = std::env::var("DRIVE_SCRIPT") {
        play(&std::fs::read_to_string(script).unwrap());
    } else if cfg!(unix) {
        // On Windows the home folder cannot be replaced, and this must not touch the real one.
        handles_files();
    }
}

fn handles_files() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    // SAFETY: nothing else runs yet.
    unsafe {
        std::env::set_var("HOME", &home);
        std::env::remove_var("XDG_CACHE_HOME");
    }
    std::fs::create_dir(home.join("Folder")).unwrap();
    std::fs::write(home.join("a.txt"), "a").unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("dropped.txt"), "d").unwrap();
    let exists = |path: &str| assert!(home.join(path).exists(), "{path} is missing");
    let command = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };

    let mut d = Driver::new(Settings::default(), false);
    // Below the title bar that the other systems have.
    let top = if cfg!(target_os = "macos") {
        0.
    } else {
        TITLE_BAR
    };
    let (folder, file) = (136. + top, 164. + top);

    d.drag(400., file, 400., folder, None);
    d.wait(400);
    exists("Folder/a.txt");

    // The same name again: the copy gets another one.
    d.click(400., file, MouseButton::Left, 1, Modifiers::none());
    d.key(&format!("{command}-c {command}-v"));
    d.wait(400);
    exists("a 2.txt");

    d.key("f2");
    d.wait(100);
    d.key("b enter");
    d.wait(300);
    exists("b.txt");
    exists("a 2.txt");

    d.key(&format!("{command}-shift-n"));
    d.wait(100);
    d.key("n e w enter");
    d.wait(300);
    exists("new");

    d.click(400., folder, MouseButton::Left, 2, Modifiers::none());
    d.wait(300);
    let position = point(px(600.), px(500.));
    let paths = ExternalPaths([outside.path().join("dropped.txt")].into_iter().collect());
    d.event(PlatformInput::FileDrop(FileDropEvent::Entered {
        position,
        paths,
    }));
    d.event(PlatformInput::FileDrop(FileDropEvent::Submit { position }));
    d.wait(400);
    exists("Folder/dropped.txt");

    for view in 1..=4 {
        d.key(&format!("{command}-{view}"));
        d.wait(100);
    }
    // A click inside an open branch of the tree does not leave the folder.
    d.key(&format!("{command}-3 {command}-up"));
    d.wait(300);
    d.click(284., folder, MouseButton::Left, 1, Modifiers::none());
    d.wait(300);
    d.click(400., file, MouseButton::Left, 1, Modifiers::none());
    d.key(&format!("{command}-shift-n"));
    d.wait(100);
    d.key("t r e e enter");
    d.wait(300);
    exists("tree");

    // The side buttons of a mouse.
    d.click(400., folder, MouseButton::Left, 2, Modifiers::none());
    d.wait(300);
    d.click(700., 500., BACK, 1, Modifiers::none());
    d.click(700., 500., FORWARD, 1, Modifiers::none());
    d.wait(300);
    d.key(&format!("{command}-alt-c"));
    let copied = d.cx.update(|cx| cx.read_from_clipboard()).unwrap();
    let path = home.join("Folder").display().to_string();
    assert_eq!(copied.text(), Some(path));
    d.click(700., 500., BACK, 1, Modifiers::none());
    d.wait(300);

    // Two folders next to each other: what is dragged from one side to the other is copied.
    d.key(&format!("{command}-2 {command}-\\"));
    d.wait(300);
    let (first, second, third) = (198. + top, 226. + top, 254. + top);
    d.click(800., second, MouseButton::Left, 2, Modifiers::none());
    d.wait(300);
    d.drag(340., first, 900., 500., None);
    d.wait(400);
    exists("new/Folder/a.txt");

    d.click(340., third, MouseButton::Left, 1, Modifiers::none());
    d.key(&format!("{command}-alt-c"));
    let copied = d.cx.update(|cx| cx.read_from_clipboard()).unwrap();
    let path = home.join("tree").display().to_string();
    assert_eq!(copied.text(), Some(path));

    // “Copy to…” starts in the same folder; a click goes into “new”.
    d.key(&format!("{command}-shift-c"));
    d.wait(400);
    d.click(600., 214., MouseButton::Left, 1, Modifiers::none());
    d.wait(300);
    d.key("enter");
    d.wait(400);
    exists("new/tree");
    d.key(&format!("{command}-\\"));

    // Hides the sidebar, shows the logs, and back.
    d.key(&format!("{command}-b {command}-j"));
    d.wait(300);
    d.key(&format!("{command}-b {command}-j"));

    // An image shows a small picture of itself, which is kept.
    image::RgbaImage::new(300, 300)
        .save(home.join("picture.png"))
        .unwrap();
    d.key(&format!("{command}-1 {command}-r"));
    d.wait(600);
    let thumbnails = dirs::cache_dir()
        .unwrap()
        .join("com.iagapie.drive/thumbnails/local");
    assert_eq!(std::fs::read_dir(thumbnails).unwrap().count(), 1);
    println!("the window handles files: ok");
}

fn play(script: &str) {
    let mut d = Driver::new(Settings::default(), true);
    for line in script
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        let n: Vec<f32> = rest.split(' ').filter_map(|n| n.parse().ok()).collect();
        let none = Modifiers::none();
        match command {
            "click" => d.click(n[0], n[1], MouseButton::Left, 1, none),
            "double" => d.click(n[0], n[1], MouseButton::Left, 2, none),
            "right" => d.click(n[0], n[1], MouseButton::Right, 1, none),
            "command" => d.click(n[0], n[1], MouseButton::Left, 1, Modifiers::command()),
            "shift" => d.click(n[0], n[1], MouseButton::Left, 1, Modifiers::shift()),
            "drag" => d.drag(n[0], n[1], n[2], n[3], rest.split(' ').nth(4)),
            "key" => d.key(rest),
            "type" => rest.chars().for_each(|c| {
                d.key(&if c == ' ' {
                    "space".into()
                } else {
                    c.to_string()
                })
            }),
            "wheel" => d.wheel(n[0], n[1], n[2], n[3]),
            "sh" => drop(
                std::process::Command::new("sh")
                    .arg("-c")
                    .arg(rest)
                    .status(),
            ),
            "wait" => d.wait(n[0] as u64),
            "shot" => d.shot(rest, 300),
            // Without the wait, for what moves.
            "snap" => d.shot(rest, 0),
            "back" => d.click(n[0], n[1], BACK, 1, none),
            "forward" => d.click(n[0], n[1], FORWARD, 1, none),
            _ => panic!("{line}?"),
        }
    }
}
