//! SFTP over an SSH session.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::{StreamExt, stream};
use russh_sftp::{
    client::{SftpSession, fs::Metadata},
    protocol::OpenFlags,
};
use tokio::{io::AsyncWriteExt, sync::Mutex};

use crate::{
    provider::{
        Connect, Details, Entry, Field, Kind, Provider, ProviderInfo, Reader, Shell, join, parent,
        temp_name, trail,
    },
    ssh::{FIELDS as SSH, SshConfig, SshSession},
};

pub static INFO: ProviderInfo = ProviderInfo {
    id: "sftp",
    label: "SFTP",
    icon: "folder-lock",
    note: "",
    fields: &[
        SSH[0], SSH[1], SSH[2], SSH[3], SSH[4], SSH[5], SSH[6], FOLDER, SSH[7],
    ],
    connect: |c| Box::pin(connect(c)),
};

pub(super) const FOLDER: Field = Field::text("folder", "Open in folder")
    .placeholder("Home folder")
    .hint("Optional.");

struct Sftp {
    session: SshSession,
    sftp: Mutex<Option<Arc<SftpSession>>>,
    folder: String,
}

async fn connect(c: Connect) -> Result<Arc<dyn Provider>> {
    let provider = Sftp {
        session: SshSession::new(SshConfig::new(&c.values, "")?, c.net),
        sftp: Mutex::new(None),
        folder: c.values.get("folder").into(),
    };
    provider.sftp().await?;
    Ok(Arc::new(provider))
}

fn entry(path: String, name: String, link: bool, m: &Metadata) -> Entry {
    let kind = if m.file_type().is_dir() {
        Kind::Folder
    } else {
        Kind::File
    };
    let mut e = Entry::new(path, name, kind);
    e.link = link;
    e.size = if e.is_dir() { None } else { m.size };
    e.modified = m.mtime.map(i64::from);
    e.mode = m.permissions.map(|p| p & 0o7777);
    e
}

impl Sftp {
    async fn sftp(&self) -> Result<Arc<SftpSession>> {
        let mut slot = self.sftp.lock().await;
        if let Some(s) = slot.as_ref()
            && self.session.is_open().await
        {
            return Ok(s.clone());
        }
        let s = Arc::new(self.session.open_sftp().await?);
        *slot = Some(s.clone());
        Ok(s)
    }

    /// Renames over an existing file.
    async fn replace(&self, s: &SftpSession, from: &str, to: &str, exists: bool) -> Result<()> {
        if s.posix_rename(from, to).await? {
            return Ok(());
        }
        // Without the OpenSSH extension a rename fails when the target exists.
        if exists {
            s.remove_file(to).await?;
        }
        Ok(s.rename(from, to).await?)
    }
}

#[async_trait]
impl Provider for Sftp {
    async fn is_open(&self) -> bool {
        self.session.is_open().await
    }

    async fn start(&self) -> Result<Vec<Entry>> {
        let folder = if self.folder.is_empty() {
            "."
        } else {
            &self.folder
        };
        let path = self
            .sftp()
            .await?
            .canonicalize(folder)
            .await
            .with_context(|| format!("Cannot open {folder}"))?;
        Ok(trail(&path.to_string()))
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let s = &self.sftp().await?;
        let read = s
            .read_dir(dir)
            .await
            .with_context(|| format!("Cannot open {dir}"))?;
        Ok(stream::iter(read)
            .map(|item| async move {
                let name = item.file_name().to_string();
                let path = join(dir, &name);
                let meta = item.metadata();
                if !meta.file_type().is_symlink() {
                    return entry(path, name, false, &meta);
                }
                // What the link points to; a broken one stays a plain file.
                let target = s.metadata(path.as_str()).await.unwrap_or(meta);
                entry(path, name, true, &target)
            })
            .buffered(32)
            .collect()
            .await)
    }

    async fn details(&self, e: &Entry) -> Result<Details> {
        let m = self.sftp().await?.metadata(e.id.as_str()).await?;
        Ok(Details {
            owner: m.user.or(m.uid.map(|u| u.to_string())),
            group: m.group.or(m.gid.map(|g| g.to_string())),
            can_set_mode: true,
            ..Default::default()
        })
    }

    async fn read(&self, file: &Entry) -> Result<Reader> {
        let f = self
            .sftp()
            .await?
            .open(file.id.as_str())
            .await
            .with_context(|| format!("Cannot open {}", file.name))?;
        Ok(Box::pin(f))
    }

    async fn write(
        &self,
        dir: &str,
        name: &str,
        _size: Option<u64>,
        replace: Option<&Entry>,
        mut data: Reader,
    ) -> Result<()> {
        let s = self.sftp().await?;
        let tmp = join(dir, &temp_name(name));
        let result = async {
            let flags = OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE;
            let mut f = s.open_with_flags(tmp.as_str(), flags).await?;
            // The default 8 KiB buffer would mean a packet for each.
            let mut data = tokio::io::BufReader::with_capacity(256 * 1024, &mut data);
            tokio::io::copy_buf(&mut data, &mut f).await?;
            f.flush().await?;
            f.close().await?;
            if let Some(mode) = replace.and_then(|r| r.mode) {
                let attrs = Metadata {
                    permissions: Some(mode),
                    ..Metadata::empty()
                };
                s.set_metadata(tmp.as_str(), attrs).await?;
            }
            self.replace(&s, &tmp, &join(dir, name), replace.is_some())
                .await
        }
        .await;
        if result.is_err() {
            let _ = s.remove_file(tmp.as_str()).await;
        }
        result.with_context(|| format!("Cannot write {name}"))
    }

    async fn mkdir(&self, dir: &str, name: &str) -> Result<Entry> {
        let path = join(dir, name);
        let s = self.sftp().await?;
        s.create_dir(path.as_str())
            .await
            .with_context(|| format!("Cannot create {name}"))?;
        let meta = s.metadata(path.as_str()).await?;
        Ok(entry(path, name.into(), false, &meta))
    }

    async fn remove(&self, e: &Entry) -> Result<()> {
        let s = self.sftp().await?;
        let failed = |e: &Entry| format!("Cannot delete {}", e.name);
        if !e.is_dir() || e.link {
            return s
                .remove_file(e.id.as_str())
                .await
                .with_context(|| failed(e));
        }
        // Folders are removed after what is in them, deepest first.
        let (mut stack, mut folders) = (vec![e.clone()], Vec::new());
        while let Some(dir) = stack.pop() {
            for child in self.list(&dir.id).await? {
                if child.is_dir() && !child.link {
                    stack.push(child);
                } else {
                    s.remove_file(child.id.as_str())
                        .await
                        .with_context(|| failed(&child))?;
                }
            }
            folders.push(dir);
        }
        for dir in folders.iter().rev() {
            s.remove_dir(dir.id.as_str())
                .await
                .with_context(|| failed(dir))?;
        }
        Ok(())
    }

    async fn rename(&self, e: &Entry, name: &str) -> Result<()> {
        // Plain SFTP rename: refuses to overwrite.
        self.sftp()
            .await?
            .rename(e.id.as_str(), join(parent(&e.id), name))
            .await
            .with_context(|| format!("Cannot rename {}", e.name))
    }

    async fn set_mode(&self, e: &Entry, mode: u32) -> Result<()> {
        let attrs = Metadata {
            permissions: Some(mode),
            ..Metadata::empty()
        };
        self.sftp()
            .await?
            .set_metadata(e.id.as_str(), attrs)
            .await
            .with_context(|| format!("Cannot change the permissions of {}", e.name))
    }

    fn has_shell(&self) -> bool {
        true
    }

    async fn shell(&self, cols: u32, rows: u32) -> Result<Shell> {
        self.session.shell(cols, rows).await
    }
}
