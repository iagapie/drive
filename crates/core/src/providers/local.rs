//! This computer's disk. Not in the registry: it needs no connection.

use std::{
    fs::Metadata,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use tokio::{fs, io::AsyncWriteExt};

use crate::provider::{Details, Entry, Kind, Provider, Reader, temp_name};

pub struct Local {
    /// Deletes to the system trash. Off only in tests.
    pub trash: bool,
}

/// The id of the list of drives on Windows.
const DRIVES: &str = "";

fn entry(path: &Path, name: String, link: bool, meta: Option<&Metadata>) -> Entry {
    let dir = meta.is_some_and(Metadata::is_dir);
    let kind = if dir { Kind::Folder } else { Kind::File };
    let mut e = Entry::new(path.to_string_lossy(), name, kind);
    e.link = link;
    if let Some(meta) = meta {
        e.size = (!dir).then_some(meta.len());
        e.modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        #[cfg(unix)]
        {
            e.mode = Some(std::os::unix::fs::MetadataExt::mode(meta) & 0o7777);
        }
    }
    e
}

/// The entry at a path, following a link for everything but the `link` flag.
pub fn stat(path: &Path) -> Result<Entry> {
    let own = std::fs::symlink_metadata(path)
        .with_context(|| format!("Cannot open {}", path.display()))?;
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned();
    if own.is_symlink() {
        // A broken link has no target to describe.
        return Ok(entry(
            path,
            name,
            true,
            std::fs::metadata(path).ok().as_ref(),
        ));
    }
    Ok(entry(path, name, false, Some(&own)))
}

fn child(dir: &str, name: &str) -> Result<PathBuf> {
    let path = Path::new(dir).join(name);
    // A name with a separator or a drive letter would land somewhere else.
    if path.parent() != Some(Path::new(dir)) || path.file_name() != Some(name.as_ref()) {
        bail!("“{name}” cannot be used as a name here")
    }
    Ok(path)
}

pub fn trail(path: &Path) -> Vec<Entry> {
    let mut out: Vec<_> = path
        .ancestors()
        .map(|p| {
            let name = p.file_name().unwrap_or(p.as_os_str()).to_string_lossy();
            Entry::new(p.to_string_lossy(), name, Kind::Folder)
        })
        .filter(|e| !e.id.is_empty())
        .collect();
    if cfg!(windows) {
        out.push(Entry::new(DRIVES, "This PC", Kind::Folder));
    }
    out.reverse();
    out
}

#[async_trait]
impl Provider for Local {
    async fn start(&self) -> Result<Vec<Entry>> {
        Ok(trail(
            &dirs::home_dir().ok_or_else(|| anyhow!("No home folder"))?,
        ))
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        if cfg!(windows) && dir == DRIVES {
            return Ok(('A'..='Z')
                .map(|c| format!("{c}:\\"))
                .filter(|p| Path::new(p).exists())
                .map(|p| Entry::new(p.clone(), p, Kind::Folder))
                .collect());
        }
        let dir = dir.to_string();
        // One trip to a blocking thread, instead of one for every file.
        tokio::task::spawn_blocking(move || {
            let items = std::fs::read_dir(&dir).with_context(|| format!("Cannot open {dir}"))?;
            // A file deleted meanwhile is simply not there.
            Ok(items
                .filter_map(|item| stat(&item.ok()?.path()).ok())
                .collect())
        })
        .await?
    }

    async fn details(&self, e: &Entry) -> Result<Details> {
        #[allow(unused_mut)]
        let mut d = Details {
            can_set_mode: cfg!(unix),
            ..Default::default()
        };
        #[cfg(unix)]
        {
            // The standard library only knows the numbers of the owner and the group.
            let out = tokio::process::Command::new("ls")
                .args(["-ldL", "--", &e.id])
                .output()
                .await?;
            let line = String::from_utf8_lossy(&out.stdout).into_owned();
            let mut words = line.split_whitespace().skip(2).map(String::from);
            (d.owner, d.group) = (words.next(), words.next());
        }
        #[cfg(windows)]
        {
            let read_only = fs::metadata(&e.id).await?.permissions().readonly();
            d.extra.push((
                "Read-only".into(),
                if read_only { "Yes" } else { "No" }.into(),
            ));
        }
        Ok(d)
    }

    async fn read(&self, file: &Entry) -> Result<Reader> {
        let f = fs::File::open(&file.id)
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
        let path = child(dir, name)?;
        let tmp = child(dir, &temp_name(name))?;
        let result = async {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .await?;
            tokio::io::copy(&mut data, &mut f).await?;
            f.flush().await?;
            f.sync_all().await?;
            drop(f);
            if let Some(old) = replace
                && let Ok(meta) = fs::metadata(&old.id).await
            {
                fs::set_permissions(&tmp, meta.permissions()).await?;
            }
            fs::rename(&tmp, &path).await?;
            anyhow::Ok(())
        }
        .await;
        if result.is_err() {
            let _ = fs::remove_file(&tmp).await;
        }
        result.with_context(|| format!("Cannot write {name}"))
    }

    async fn mkdir(&self, dir: &str, name: &str) -> Result<Entry> {
        let path = child(dir, name)?;
        fs::create_dir(&path)
            .await
            .with_context(|| format!("Cannot create {name}"))?;
        stat(&path)
    }

    async fn remove(&self, e: &Entry) -> Result<()> {
        if self.trash {
            let path = e.id.clone();
            return tokio::task::spawn_blocking(move || {
                #[allow(unused_mut)]
                let mut context = trash::TrashContext::new();
                // The default asks Finder, which needs a permission from the user.
                #[cfg(target_os = "macos")]
                trash::macos::TrashContextExtMacos::set_delete_method(
                    &mut context,
                    trash::macos::DeleteMethod::NsFileManager,
                );
                context.delete(path)
            })
            .await?
            .with_context(|| format!("Cannot move {} to the trash", e.name));
        }
        if e.is_dir() && !e.link {
            fs::remove_dir_all(&e.id).await?;
        } else {
            fs::remove_file(&e.id).await?;
        }
        Ok(())
    }

    async fn rename(&self, e: &Entry, name: &str) -> Result<()> {
        let from = Path::new(&e.id);
        let dir = from
            .parent()
            .ok_or_else(|| anyhow!("A drive cannot be renamed"))?;
        fs::rename(from, child(&dir.to_string_lossy(), name)?)
            .await
            .with_context(|| format!("Cannot rename {}", e.name))
    }

    fn removes_forever(&self) -> bool {
        !self.trash
    }

    #[cfg(unix)]
    async fn set_mode(&self, e: &Entry, mode: u32) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&e.id, std::fs::Permissions::from_mode(mode))
            .await
            .with_context(|| format!("Cannot change the permissions of {}", e.name))
    }

    fn clean_name(&self, name: &str) -> String {
        let bad: &[char] = if cfg!(windows) {
            &[
                '/', '\\', ':', '*', '?', '"', '<', '>', '|', '\0', '\n', '\r', '\t',
            ]
        } else {
            &['/', '\0']
        };
        let mut name = name.replace(bad, "_");
        if cfg!(windows) {
            // Windows drops trailing dots and spaces, and reserves device names.
            name = name.trim_end_matches(['.', ' ']).to_string();
            let stem = name.split('.').next().unwrap_or("").to_uppercase();
            let numbered = |p: &str| {
                stem.strip_prefix(p)
                    .is_some_and(|n| n.len() == 1 && n != "0")
            };
            if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || numbered("COM")
                || numbered("LPT")
            {
                name.insert(0, '_');
            }
        }
        if matches!(name.as_str(), "" | "." | "..") {
            "_".into()
        } else {
            name
        }
    }

    fn ignores_case(&self) -> bool {
        cfg!(any(target_os = "macos", windows))
    }

    fn local_path(&self, e: &Entry) -> Option<PathBuf> {
        Some(e.id.clone().into())
    }
}
