//! The contract every provider implements. See docs/adding-a-provider.md.

use std::{path::PathBuf, pin::Pin, sync::Arc};

use anyhow::{Result, bail};
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{net::Net, profile::Values};

pub type Reader = Pin<Box<dyn AsyncRead + Send>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Folder,
    File,
}

/// A file or folder. `id` belongs to the provider: a path for most, an opaque id for
/// Google Drive, where two files in one folder may share a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// A symbolic link; `kind` is what it points to. Never followed when deleting.
    pub link: bool,
    pub size: Option<u64>,
    /// Unix seconds.
    pub modified: Option<i64>,
    /// Unix permission bits.
    pub mode: Option<u32>,
    pub mime: Option<String>,
}

impl Entry {
    pub fn new(id: impl Into<String>, name: impl Into<String>, kind: Kind) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind,
            link: false,
            size: None,
            modified: None,
            mode: None,
            mime: None,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Folder
    }
}

/// What the Properties dialog shows besides the entry itself.
#[derive(Clone, Debug, Default)]
pub struct Details {
    pub owner: Option<String>,
    pub group: Option<String>,
    /// Who has access and how, for providers with access lists instead of mode bits.
    pub grants: Vec<(String, String)>,
    pub extra: Vec<(String, String)>,
    /// Whether [`Provider::set_mode`] works.
    pub can_set_mode: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub files: u64,
}

/// An interactive shell on the server.
pub struct Shell {
    pub output: tokio::sync::mpsc::Receiver<Vec<u8>>,
    pub input: tokio::sync::mpsc::Sender<ShellInput>,
}

pub enum ShellInput {
    Data(Vec<u8>),
    Resize { cols: u32, rows: u32 },
}

/// A method added here also has to be passed on in `watched.rs`.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Whether the connection is up, as far as is known without asking the server.
    async fn is_open(&self) -> bool {
        true
    }

    /// The folders from the root to the one a new tab opens in (at least one).
    async fn start(&self) -> Result<Vec<Entry>>;

    async fn list(&self, dir: &str) -> Result<Vec<Entry>>;

    async fn details(&self, entry: &Entry) -> Result<Details>;

    async fn read(&self, file: &Entry) -> Result<Reader>;

    /// A small picture of the file, when the server has one. Otherwise the app reads image
    /// files whole.
    async fn thumbnail(&self, _file: &Entry) -> Result<Option<Reader>> {
        Ok(None)
    }

    /// Creates `name` in `dir`, or replaces `replace`. An interrupted write must leave an
    /// existing file as it was, and must not leave a partial one under `name`.
    async fn write(
        &self,
        dir: &str,
        name: &str,
        size: Option<u64>,
        replace: Option<&Entry>,
        data: Reader,
    ) -> Result<()>;

    async fn mkdir(&self, dir: &str, name: &str) -> Result<Entry>;

    /// Deletes a file, or a folder with everything in it.
    async fn remove(&self, entry: &Entry) -> Result<()>;

    async fn rename(&self, entry: &Entry, name: &str) -> Result<()>;

    /// Whether [`Provider::remove`] cannot be undone (no trash).
    fn removes_forever(&self) -> bool {
        true
    }

    /// Copies on the server, without passing the data through this computer. `false`
    /// means it cannot, and the engine streams instead.
    async fn copy(
        &self,
        _entry: &Entry,
        _dir: &str,
        _name: &str,
        _replace: Option<&Entry>,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Bytes and files under a folder. `progress` gets running totals.
    async fn usage(&self, dir: &Entry, progress: &(dyn Fn(Usage) + Send + Sync)) -> Result<Usage> {
        let mut total = Usage::default();
        let mut stack = vec![dir.id.clone()];
        while let Some(dir) = stack.pop() {
            for e in self.list(&dir).await? {
                if e.is_dir() {
                    if !e.link {
                        stack.push(e.id);
                    }
                } else {
                    total.files += 1;
                    total.bytes += e.size.unwrap_or(0);
                }
            }
            progress(total);
        }
        Ok(total)
    }

    async fn set_mode(&self, _entry: &Entry, _mode: u32) -> Result<()> {
        bail!("Permissions cannot be changed here")
    }

    /// The name a downloaded copy gets (Google documents gain an Office extension).
    fn download_name(&self, entry: &Entry) -> String {
        entry.name.clone()
    }

    /// The full path to show and copy, for the folders from the root down to an entry, and the
    /// entry itself. Replace it when ids are not paths.
    fn path(&self, trail: &[Entry]) -> String {
        trail.last().map(|e| e.id.clone()).unwrap_or_default()
    }

    /// Turns a name from elsewhere into one that can be stored here, and that cannot
    /// point outside the folder it is written to.
    fn clean_name(&self, name: &str) -> String {
        let name = name.replace(['/', '\0', '\n', '\r'], "_");
        if matches!(name.as_str(), "" | "." | "..") {
            "_".into()
        } else {
            name
        }
    }

    /// Whether `a` and `A` are the same file.
    fn ignores_case(&self) -> bool {
        false
    }

    /// Where the entry already is on this computer.
    fn local_path(&self, _entry: &Entry) -> Option<PathBuf> {
        None
    }

    fn has_shell(&self) -> bool {
        false
    }

    async fn shell(&self, _cols: u32, _rows: u32) -> Result<Shell> {
        bail!("This connection has no terminal")
    }
}

/// One setting of a connection; the connection dialog is built from these.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: FieldKind,
    pub default: &'static str,
    pub placeholder: &'static str,
    pub hint: &'static str,
    pub required: bool,
    /// Shown only while another field has this value.
    pub when: Option<(&'static str, &'static str)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FieldKind {
    Text,
    /// Kept in the system keychain.
    Secret,
    /// A secret the provider stores itself after signing in; the UI only offers to forget it.
    Token,
    File,
    Switch,
    Select(&'static [(&'static str, &'static str)]),
}

impl Field {
    pub const fn text(key: &'static str, label: &'static str) -> Self {
        Self::of(key, label, FieldKind::Text)
    }
    pub const fn secret(key: &'static str, label: &'static str) -> Self {
        Self::of(key, label, FieldKind::Secret)
    }
    pub const fn of(key: &'static str, label: &'static str, kind: FieldKind) -> Self {
        Self {
            key,
            label,
            kind,
            default: "",
            placeholder: "",
            hint: "",
            required: false,
            when: None,
        }
    }
    pub const fn default(mut self, value: &'static str) -> Self {
        self.default = value;
        self
    }
    pub const fn placeholder(mut self, text: &'static str) -> Self {
        self.placeholder = text;
        self
    }
    pub const fn hint(mut self, text: &'static str) -> Self {
        self.hint = text;
        self
    }
    pub const fn required(mut self) -> Self {
        self.required = true;
        self
    }
    pub const fn when(mut self, key: &'static str, value: &'static str) -> Self {
        self.when = Some((key, value));
        self
    }
}

pub type Remember = Arc<dyn Fn(&str, &str) + Send + Sync>;
pub type OpenUrl = Arc<dyn Fn(&str) + Send + Sync>;
pub type Connecting = BoxFuture<'static, Result<Arc<dyn Provider>>>;

/// What a provider gets to open a connection.
#[derive(Clone)]
pub struct Connect {
    pub values: Values,
    pub net: Arc<Net>,
    /// Saves a value learnt while connecting (an OAuth token) with the connection.
    pub remember: Remember,
    /// Opens a page in the user's browser, to sign in.
    pub open_url: OpenUrl,
}

pub struct ProviderInfo {
    pub id: &'static str,
    pub label: &'static str,
    /// A Lucide icon name.
    pub icon: &'static str,
    pub note: &'static str,
    pub fields: &'static [Field],
    pub connect: fn(Connect) -> Connecting,
}

/// Rejects names that would escape the folder or that servers cannot store.
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        bail!("Enter a name")
    }
    if name.contains(['/', '\0', '\n', '\r']) {
        bail!("A name cannot contain “/” or line breaks")
    }
    Ok(())
}

/// Creates a folder unless the name is taken.
pub async fn mkdir(provider: &dyn Provider, dir: &str, name: &str) -> Result<Entry> {
    check_free(provider, dir, None, name).await?;
    provider.mkdir(dir, name.trim()).await
}

/// Renames an entry of `dir` unless the name is taken: many servers would overwrite.
pub async fn rename(provider: &dyn Provider, dir: &str, entry: &Entry, name: &str) -> Result<()> {
    if name.trim() == entry.name {
        return Ok(());
    }
    check_free(provider, dir, Some(entry), name).await?;
    provider.rename(entry, name.trim()).await
}

async fn check_free(p: &dyn Provider, dir: &str, except: Option<&Entry>, name: &str) -> Result<()> {
    let name = name.trim();
    check_name(name)?;
    if p.clean_name(name) != name {
        bail!("“{name}” cannot be used as a name here")
    }
    let same = |other: &str| {
        other == name || p.ignores_case() && other.to_lowercase() == name.to_lowercase()
    };
    let taken = p
        .list(dir)
        .await?
        .iter()
        .any(|e| same(&e.name) && except.is_none_or(|x| x.id != e.id));
    if taken {
        bail!("“{name}” already exists")
    }
    Ok(())
}

/// Joins a name to a slash-separated folder path.
pub fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

/// The folder a slash-separated path is in.
pub fn parent(path: &str) -> &str {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) | None => "/",
        Some((dir, _)) => dir,
    }
}

/// The folders from the root down to a slash-separated path.
pub fn trail(path: &str) -> Vec<Entry> {
    let mut out = vec![Entry::new("/", "/", Kind::Folder)];
    let mut at = String::new();
    for name in path.split('/').filter(|n| !n.is_empty()) {
        at = format!("{at}/{name}");
        out.push(Entry::new(at.clone(), name, Kind::Folder));
    }
    out
}

/// A reader over chunks sent by a task.
pub(crate) fn channel_reader(rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>) -> Reader {
    let stream = futures::stream::unfold(rx, |mut rx| async {
        rx.recv()
            .await
            .map(|item| (item.map(std::io::Cursor::new), rx))
    });
    Box::pin(tokio_util::io::StreamReader::new(stream))
}

/// Reads until `size` bytes are there or the data ends.
pub(crate) async fn read_chunk(data: &mut Reader, size: usize) -> std::io::Result<Vec<u8>> {
    let mut chunk = Vec::new();
    data.take(size as u64).read_to_end(&mut chunk).await?;
    Ok(chunk)
}

/// A hidden sibling to write to before renaming over the real name.
pub fn temp_name(name: &str) -> String {
    // Long names would pass the usual 255-byte limit with the suffix.
    let short: String = name.chars().take(40).collect();
    format!(".{short}.{:08x}.drive-part", rand::random::<u32>())
}
