//! What the app remembers between runs, besides connections.

use drive_core::profile::{config_dir, write_atomic};
use gpui::{App, Global};
use serde::{Deserialize, Serialize};

use crate::{browser::View, sort::Sort};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    pub view: View,
    pub sort: Sort,
    pub hidden_files: bool,
    /// Whether icons of images on servers show the image, which has to be downloaded.
    pub thumbnails: bool,
    pub sidebar: f32,
    pub sidebar_hidden: bool,
    /// The height of the log panel, when it was changed.
    pub logs: Option<f32>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            view: View::default(),
            sort: Sort::default(),
            hidden_files: false,
            thumbnails: true,
            sidebar: 260.,
            sidebar_hidden: false,
            logs: None,
        }
    }
}

impl Global for Settings {}

impl Settings {
    pub fn load() -> Self {
        let file = config_dir().and_then(|d| Ok(std::fs::read(d.join("settings.json"))?));
        // A damaged file costs the user a few preferences, not the app.
        file.ok()
            .and_then(|f| serde_json::from_slice(&f).ok())
            .unwrap_or_default()
    }

    pub fn change(cx: &mut App, change: impl FnOnce(&mut Self)) {
        let mut new = cx.global::<Self>().clone();
        change(&mut new);
        cx.set_global(new);
        cx.refresh_windows();
    }

    /// Called when the app quits.
    pub fn save(cx: &App) {
        if let (Ok(dir), Ok(json)) = (config_dir(), serde_json::to_vec_pretty(cx.global::<Self>()))
        {
            let _ = write_atomic(&dir.join("settings.json"), &json);
        }
    }
}
