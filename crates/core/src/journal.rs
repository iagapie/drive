//! What happened, for the log panel. Kept in memory only: it holds the names of files.

use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock, Mutex},
};

use tokio::sync::watch;

const KEPT: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Error,
}

#[derive(Debug)]
pub struct Line {
    pub at: jiff::Timestamp,
    pub level: Level,
    /// The connection it is about.
    pub source: String,
    pub text: String,
}

static LINES: Mutex<VecDeque<Arc<Line>>> = Mutex::new(VecDeque::new());
static CHANGES: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::Sender::new(()));

pub fn add(level: Level, source: &str, text: impl Into<String>) {
    let text = text.into().split_whitespace().collect::<Vec<_>>().join(" ");
    let line = Line {
        at: jiff::Timestamp::now(),
        level,
        source: source.into(),
        text,
    };
    let mut lines = LINES.lock().unwrap();
    if lines.len() == KEPT {
        lines.pop_front();
    }
    lines.push_back(Arc::new(line));
    drop(lines);
    CHANGES.send_replace(());
}

pub fn info(source: &str, text: impl Into<String>) {
    add(Level::Info, source, text)
}

pub fn error(source: &str, text: impl Into<String>) {
    add(Level::Error, source, text)
}

/// The oldest first.
pub fn lines() -> Vec<Arc<Line>> {
    LINES.lock().unwrap().iter().cloned().collect()
}

pub fn clear() {
    LINES.lock().unwrap().clear();
    CHANGES.send_replace(());
}

/// Tells when there is something new.
pub fn changes() -> watch::Receiver<()> {
    CHANGES.subscribe()
}
