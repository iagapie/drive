//! Every provider is wrapped in this: it writes what happens to the journal, and knows
//! whether the connection still works.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use async_trait::async_trait;

use crate::{Details, Entry, Provider, Reader, Usage, journal, net::Net, provider::Shell};

/// A server that does not answer a check in this time counts as lost.
const PATIENCE: Duration = Duration::from_secs(20);

pub struct Watched {
    name: String,
    inner: Arc<dyn Provider>,
    net: Arc<Net>,
    /// Why the last check failed.
    lost: Mutex<Option<String>>,
    checking: tokio::sync::Mutex<()>,
}

impl Watched {
    pub fn new(name: &str, inner: Arc<dyn Provider>, net: Arc<Net>) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            inner,
            net,
            lost: Mutex::default(),
            checking: Default::default(),
        })
    }

    /// Why the connection does not work right now, without asking the server.
    pub async fn lost(&self) -> Option<String> {
        if !self.net.is_open().await {
            return Some("The SSH tunnel was closed".into());
        }
        if !self.inner.is_open().await {
            return Some("The connection was closed".into());
        }
        self.lost.lock().unwrap().clone()
    }

    /// Connects again.
    pub async fn reconnect(&self) -> Result<()> {
        let _one = self.checking.lock().await;
        journal::info(&self.name, "Connecting again");
        self.check().await?;
        journal::info(&self.name, "Connected");
        Ok(())
    }

    /// Asks the server for something. Providers connect by themselves when they need to.
    async fn check(&self) -> Result<()> {
        let ask = async {
            let start = self.inner.start().await?;
            let folder = start
                .last()
                .ok_or_else(|| anyhow!("There is no folder to open"))?;
            self.inner.list(&folder.id).await.map(drop)
        };
        let result = tokio::time::timeout(PATIENCE, ask)
            .await
            .unwrap_or_else(|_| Err(anyhow!("The server does not answer")));
        *self.lost.lock().unwrap() = result.as_ref().err().map(|e| format!("{e:#}"));
        result
    }

    async fn run<T>(
        &self,
        what: String,
        work: impl Future<Output = Result<T>>,
        found: impl FnOnce(&T) -> String,
    ) -> Result<T> {
        let start = Instant::now();
        let result = work.await;
        let took = start.elapsed().as_millis();
        match &result {
            Ok(value) => {
                *self.lost.lock().unwrap() = None;
                journal::info(&self.name, format!("{what}{} ({took} ms)", found(value)));
            }
            Err(e) => {
                journal::error(&self.name, format!("{what}: {e:#}"));
                // Is it this file, or everything? One question is enough for many failures.
                if let Ok(_one) = self.checking.try_lock()
                    && let Err(e) = self.check().await
                {
                    journal::error(&self.name, format!("The connection does not work: {e:#}"));
                }
            }
        }
        result
    }
}

fn nothing<T>(_: &T) -> String {
    String::new()
}

/// Every method of the contract has to be here: one with a default that is left out would
/// silently use the default for all providers.
#[async_trait]
impl Provider for Watched {
    async fn is_open(&self) -> bool {
        self.lost().await.is_none()
    }

    async fn start(&self) -> Result<Vec<Entry>> {
        self.run("Find the first folder".into(), self.inner.start(), nothing)
            .await
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let found = |list: &Vec<Entry>| {
            let count = list.len();
            format!(": {count} item{}", if count == 1 { "" } else { "s" })
        };
        self.run(format!("List {dir}"), self.inner.list(dir), found)
            .await
    }

    async fn details(&self, e: &Entry) -> Result<Details> {
        self.run(
            format!("Read the details of {}", e.name),
            self.inner.details(e),
            nothing,
        )
        .await
    }

    async fn read(&self, file: &Entry) -> Result<Reader> {
        self.run(
            format!("Read {}", file.name),
            self.inner.read(file),
            nothing,
        )
        .await
    }

    /// Not in the journal: a folder has hundreds, and without one there is still the icon.
    async fn thumbnail(&self, file: &Entry) -> Result<Option<Reader>> {
        self.inner.thumbnail(file).await
    }

    async fn write(
        &self,
        dir: &str,
        name: &str,
        size: Option<u64>,
        replace: Option<&Entry>,
        data: Reader,
    ) -> Result<()> {
        let what = format!(
            "{} {name} in {dir}",
            if replace.is_some() {
                "Replace"
            } else {
                "Write"
            }
        );
        let found = |_: &()| size.map(|s| format!(": {s} bytes")).unwrap_or_default();
        self.run(
            what,
            self.inner.write(dir, name, size, replace, data),
            found,
        )
        .await
    }

    async fn mkdir(&self, dir: &str, name: &str) -> Result<Entry> {
        self.run(
            format!("Create folder {name} in {dir}"),
            self.inner.mkdir(dir, name),
            nothing,
        )
        .await
    }

    async fn remove(&self, e: &Entry) -> Result<()> {
        self.run(format!("Delete {}", e.name), self.inner.remove(e), nothing)
            .await
    }

    async fn rename(&self, e: &Entry, name: &str) -> Result<()> {
        self.run(
            format!("Rename {} to {name}", e.name),
            self.inner.rename(e, name),
            nothing,
        )
        .await
    }

    async fn copy(
        &self,
        e: &Entry,
        dir: &str,
        name: &str,
        replace: Option<&Entry>,
    ) -> Result<bool> {
        let copied = self.inner.copy(e, dir, name, replace);
        let found = |done: &bool| {
            if *done {
                ""
            } else {
                ": not possible, through this computer"
            }
            .into()
        };
        self.run(format!("Copy {} on the server", e.name), copied, found)
            .await
    }

    async fn usage(&self, dir: &Entry, progress: &(dyn Fn(Usage) + Send + Sync)) -> Result<Usage> {
        let found = |u: &Usage| format!(": {} files, {} bytes", u.files, u.bytes);
        self.run(
            format!("Add up {}", dir.name),
            self.inner.usage(dir, progress),
            found,
        )
        .await
    }

    async fn set_mode(&self, e: &Entry, mode: u32) -> Result<()> {
        let what = format!("Set the permissions of {} to {mode:o}", e.name);
        self.run(what, self.inner.set_mode(e, mode), nothing).await
    }

    async fn shell(&self, cols: u32, rows: u32) -> Result<Shell> {
        self.run(
            "Open a terminal".into(),
            self.inner.shell(cols, rows),
            nothing,
        )
        .await
    }

    fn has_shell(&self) -> bool {
        self.inner.has_shell()
    }
    fn removes_forever(&self) -> bool {
        self.inner.removes_forever()
    }
    fn download_name(&self, e: &Entry) -> String {
        self.inner.download_name(e)
    }
    fn path(&self, trail: &[Entry]) -> String {
        self.inner.path(trail)
    }
    fn clean_name(&self, name: &str) -> String {
        self.inner.clean_name(name)
    }
    fn ignores_case(&self) -> bool {
        self.inner.ignores_case()
    }
    fn local_path(&self, e: &Entry) -> Option<PathBuf> {
        self.inner.local_path(e)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use anyhow::bail;

    use super::*;
    use crate::Kind;

    /// A server that can go away.
    struct Flaky(AtomicBool);

    #[async_trait]
    impl Provider for Flaky {
        async fn start(&self) -> Result<Vec<Entry>> {
            Ok(vec![Entry::new("/", "/", Kind::Folder)])
        }
        async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
            match (self.0.load(Ordering::Relaxed), dir) {
                (true, "/") => Ok(vec![]),
                (true, _) => bail!("no such folder"),
                _ => bail!("broken pipe"),
            }
        }
        async fn details(&self, _: &Entry) -> Result<Details> {
            unreachable!()
        }
        async fn read(&self, _: &Entry) -> Result<Reader> {
            unreachable!()
        }
        async fn write(
            &self,
            _: &str,
            _: &str,
            _: Option<u64>,
            _: Option<&Entry>,
            _: Reader,
        ) -> Result<()> {
            unreachable!()
        }
        async fn mkdir(&self, _: &str, _: &str) -> Result<Entry> {
            unreachable!()
        }
        async fn remove(&self, _: &Entry) -> Result<()> {
            unreachable!()
        }
        async fn rename(&self, _: &Entry, _: &str) -> Result<()> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn tells_a_lost_connection_from_a_missing_file() {
        let server = Arc::new(Flaky(AtomicBool::new(true)));
        let p = Watched::new("watched test", server.clone(), Net::direct());
        assert!(p.list("/missing").await.is_err());
        assert_eq!(p.lost().await, None, "only the folder is missing");

        server.0.store(false, Ordering::Relaxed);
        assert!(p.list("/").await.is_err());
        assert_eq!(p.lost().await.as_deref(), Some("broken pipe"));
        assert!(p.reconnect().await.is_err());

        server.0.store(true, Ordering::Relaxed);
        p.reconnect().await.unwrap();
        assert_eq!(p.lost().await, None);
        let mine = |l: &&Arc<journal::Line>| l.source == "watched test";
        let lines = journal::lines();
        let text: Vec<_> = lines.iter().filter(mine).map(|l| l.text.as_str()).collect();
        assert_eq!(text[0], "List /missing: no such folder");
        assert_eq!(text[2], "The connection does not work: broken pipe");
        assert_eq!(text.last(), Some(&"Connected"));
    }
}
