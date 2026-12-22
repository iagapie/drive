//! The copy engine. Paste, dragging, dropping from other apps and downloading all end up
//! here: entries of one provider go to a folder of the same or another one.

use std::{
    collections::HashMap,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, ready},
    time::Duration,
};

use anyhow::{Result, bail};
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::io::{AsyncRead, ReadBuf};
pub use tokio_util::sync::CancellationToken;
use tokio_util::sync::WaitForCancellationFutureOwned;

use crate::{
    provider::{Entry, Provider, Reader, Usage},
    providers::local::Local,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Replaces a file, or merges into a folder.
    Replace,
    KeepBoth,
    Skip,
}

#[async_trait]
pub trait Observer: Send + Sync {
    /// What is done so far. Called for every chunk.
    fn progress(&self, name: &str, done: Usage);
    /// What there is to do; arrives while the copy already runs.
    fn total(&self, total: Usage);
    /// Asked when the destination has the name already. `None` cancels the copy.
    async fn conflict(&self, name: &str, folder: bool) -> Option<Choice>;
}

/// A folder to copy into.
#[derive(Clone)]
pub struct Target {
    pub provider: Arc<dyn Provider>,
    /// The ids of the folder and of the ones it is in, from the root; the folder is last.
    pub path: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub done: Usage,
    /// What was not copied, and why.
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
}

struct Job {
    from: Arc<dyn Provider>,
    to: Arc<dyn Provider>,
    observer: Arc<dyn Observer>,
    cancel: CancellationToken,
    done: Mutex<Usage>,
    failed: Mutex<Vec<(String, String)>>,
}

/// Copies `entries` into `to`. Problems with single entries end up in the summary and
/// the rest goes on.
pub async fn copy(
    from: &Arc<dyn Provider>,
    entries: &[Entry],
    to: &Target,
    observer: Arc<dyn Observer>,
    cancel: CancellationToken,
) -> Result<Summary> {
    let Some(dir) = to.path.last() else {
        bail!("No folder to copy into")
    };
    // Copying a folder into itself would never end.
    if Arc::ptr_eq(from, &to.provider)
        && let Some(e) = entries
            .iter()
            .find(|e| e.is_dir() && to.path.contains(&e.id))
    {
        bail!("“{}” cannot be copied into itself", e.name)
    }
    let job = Arc::new(Job {
        from: from.clone(),
        to: to.provider.clone(),
        observer,
        cancel,
        done: Mutex::default(),
        failed: Mutex::default(),
    });
    let work = async {
        let existing = to.provider.list(dir).await?;
        job.copy_all(entries, dir, existing, true).await;
        anyhow::Ok(())
    };
    let count = async {
        let mut total = Usage::default();
        for e in entries {
            if e.is_dir() {
                // Only the progress bar needs it: the copy itself reports a real problem.
                let u = from.usage(e, &|_| {}).await.unwrap_or_default();
                total.bytes += u.bytes;
                total.files += u.files;
            } else {
                total.bytes += e.size.unwrap_or(0);
                total.files += 1;
            }
        }
        job.observer.total(total);
        // Only the copy ends the select below.
        std::future::pending::<()>().await
    };
    tokio::select! {
        result = work => result?,
        _ = count => {}
    }
    let failed = std::mem::take(&mut *job.failed.lock().unwrap());
    let done = *job.done.lock().unwrap();
    Ok(Summary {
        done,
        failed,
        cancelled: job.cancel.is_cancelled(),
    })
}

impl Job {
    fn fold(&self, name: &str) -> String {
        if self.to.ignores_case() {
            name.to_lowercase()
        } else {
            name.to_string()
        }
    }

    fn same(&self) -> bool {
        Arc::ptr_eq(&self.from, &self.to)
    }

    fn copy_all<'a>(
        self: &'a Arc<Self>,
        entries: &'a [Entry],
        dir: &'a str,
        existing: Vec<Entry>,
        top: bool,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // What the folder has; `None` for what this copy put there.
            let mut taken: HashMap<String, Option<Entry>> = existing
                .into_iter()
                .map(|e| (self.fold(&e.name), Some(e)))
                .collect();
            // shortcut: one file at a time; run several when many small files feel slow.
            for e in entries {
                if self.cancel.is_cancelled() {
                    return;
                }
                let result = if e.link && e.is_dir() && !top {
                    // It may lead to a folder above and never end.
                    Err(anyhow::anyhow!("Links to folders are not copied"))
                } else {
                    self.copy_one(e, dir, &mut taken).await
                };
                // Cancelling makes the running copy fail, which is no news.
                if let Err(err) = result
                    && !self.cancel.is_cancelled()
                {
                    self.failed
                        .lock()
                        .unwrap()
                        .push((e.name.clone(), format!("{err:#}")));
                }
            }
        })
    }

    async fn copy_one(
        self: &Arc<Self>,
        e: &Entry,
        dir: &str,
        taken: &mut HashMap<String, Option<Entry>>,
    ) -> Result<()> {
        let mut name = self.to.clean_name(&self.from.download_name(e));
        let mut replace = None;
        if let Some(old) = taken.get(&self.fold(&name)) {
            let choice = match old {
                // Replacing a file with itself would destroy it, and two files that only
                // here have one name are both wanted.
                Some(old) if !(self.same() && old.id == e.id) => {
                    let merge = e.is_dir() && old.is_dir();
                    let Some(choice) = self.observer.conflict(&name, merge).await else {
                        self.cancel.cancel();
                        return Ok(());
                    };
                    choice
                }
                _ => Choice::KeepBoth,
            };
            match (choice, old) {
                (Choice::Skip, _) => return Ok(()),
                // A file never replaces a folder, nor the other way around.
                (Choice::Replace, Some(old)) if old.kind == e.kind => replace = Some(old.clone()),
                _ => {
                    name = (2..)
                        .map(|n| numbered(&name, n, e.is_dir()))
                        .find(|n| !taken.contains_key(&self.fold(n)))
                        .expect("some number is free");
                }
            }
        }
        self.observer.progress(&name, *self.done.lock().unwrap());
        if !e.is_dir() {
            self.copy_file(e, dir, &name, replace.as_ref()).await?;
        } else if let Some(old) = replace {
            let inside = self.from.list(&e.id).await?;
            let existing = self.to.list(&old.id).await?;
            self.copy_all(&inside, &old.id, existing, false).await;
        } else if !self.on_server(e, dir, &name, None).await? {
            let inside = self.from.list(&e.id).await?;
            let made = self.to.mkdir(dir, &name).await?;
            self.copy_all(&inside, &made.id, vec![], false).await;
        }
        taken.insert(self.fold(&name), None);
        Ok(())
    }

    async fn copy_file(
        self: &Arc<Self>,
        e: &Entry,
        dir: &str,
        name: &str,
        replace: Option<&Entry>,
    ) -> Result<()> {
        if !self.on_server(e, dir, name, replace).await? {
            let data = Box::pin(Counted {
                data: self.from.read(e).await?,
                left: e.size.unwrap_or(0),
                name: name.into(),
                job: self.clone(),
                cancelled: Box::pin(self.cancel.clone().cancelled_owned()),
            });
            let write = self.to.write(dir, name, e.size, replace, data);
            self.unless_cancelled(write).await?;
            self.done.lock().unwrap().files += 1;
        }
        Ok(())
    }

    /// Copies without moving the data through this computer, if the provider can.
    async fn on_server(
        &self,
        e: &Entry,
        dir: &str,
        name: &str,
        replace: Option<&Entry>,
    ) -> Result<bool> {
        if !self.same()
            || !self
                .unless_cancelled(self.to.copy(e, dir, name, replace))
                .await?
        {
            return Ok(false);
        }
        let mut done = Usage {
            bytes: e.size.unwrap_or(0),
            files: 1,
        };
        if e.is_dir() {
            done = self.from.usage(e, &|_| {}).await.unwrap_or_default();
        }
        let mut sum = self.done.lock().unwrap();
        sum.bytes += done.bytes;
        sum.files += done.files;
        self.observer.progress(name, *sum);
        Ok(true)
    }

    /// Gives a cancelled operation a moment to clean up, then drops it.
    async fn unless_cancelled<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let too_late = async {
            self.cancel.cancelled().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        tokio::select! {
            result = work => result,
            _ = too_late => bail!("Cancelled"),
        }
    }
}

/// `photo.jpg` → `photo 2.jpg`.
fn numbered(name: &str, n: u32, folder: bool) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !folder && !stem.is_empty() => format!("{stem} {n}.{ext}"),
        _ => format!("{name} {n}"),
    }
}

/// The source of a copy: reports progress, stops when cancelled, and fails when the data
/// ends too early, so that a dropped connection never passes for the end of a file.
struct Counted {
    data: Reader,
    left: u64,
    name: String,
    job: Arc<Job>,
    cancelled: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(std::io::Error::other("Cancelled")));
        }
        let (before, room) = (buf.filled().len(), buf.remaining());
        ready!(self.data.as_mut().poll_read(cx, buf))?;
        let n = (buf.filled().len() - before) as u64;
        if n == 0 && room > 0 && self.left > 0 {
            return Poll::Ready(Err(std::io::ErrorKind::UnexpectedEof.into()));
        }
        self.left = self.left.saturating_sub(n);
        let mut done = self.job.done.lock().unwrap();
        done.bytes += n;
        self.job.observer.progress(&self.name, *done);
        drop(done);
        Poll::Ready(Ok(()))
    }
}

/// Paths on this computer for `entries`: their own if they are here, otherwise copies in
/// a private folder. Opening files and dragging them to other apps need this.
pub async fn stage(
    from: &Arc<dyn Provider>,
    entries: &[Entry],
    observer: Arc<dyn Observer>,
    cancel: CancellationToken,
) -> Result<Vec<PathBuf>> {
    if let Some(paths) = entries.iter().map(|e| from.local_path(e)).collect() {
        return Ok(paths);
    }
    let dir = stage_root()?.join(format!("{:016x}", rand::random::<u64>()));
    tokio::fs::create_dir_all(&dir).await?;
    let local: Arc<dyn Provider> = Arc::new(Local { trash: false });
    let id = dir.to_string_lossy().into_owned();
    let to = Target {
        provider: local.clone(),
        path: vec![id.clone()],
    };
    let summary = copy(from, entries, &to, observer, cancel).await?;
    if summary.cancelled {
        bail!("Cancelled")
    }
    if let Some((name, why)) = summary.failed.first() {
        bail!("Cannot download “{name}”: {why}")
    }
    Ok(local
        .list(&id)
        .await?
        .iter()
        .filter_map(|e| local.local_path(e))
        .collect())
}

fn stage_root() -> Result<PathBuf> {
    // Not the system's temporary folder, which on Linux every user can look into.
    let Some(cache) = dirs::cache_dir() else {
        bail!("This system has no cache folder")
    };
    Ok(cache.join("com.iagapie.drive").join("opened"))
}

/// Deletes staged copies older than a day; younger ones may still be open.
pub fn clean_stage() {
    let Some(root) = stage_root().ok().and_then(|r| r.read_dir().ok()) else {
        return;
    };
    for dir in root.flatten() {
        let age = dir
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > Duration::from_secs(24 * 3600)) {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
}
