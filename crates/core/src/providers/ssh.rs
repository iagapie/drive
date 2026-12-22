//! Files through shell commands, for servers without SFTP. Copies and folder sizes run on
//! the server. Needs a POSIX `sh` with `find`, `stat`, `cat`, `cp`, `mv`, `rm`, `chmod`
//! and `awk` (Linux, BusyBox, macOS and BSD all have them).

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;

use crate::{
    provider::{
        Connect, Details, Entry, Kind, Provider, ProviderInfo, Reader, Shell, Usage, join, parent,
        temp_name, trail,
    },
    ssh::{FIELDS as SSH, SshConfig, SshSession, quote},
};

pub static INFO: ProviderInfo = ProviderInfo {
    id: "ssh",
    label: "SSH",
    icon: "square-terminal",
    note: "Works through shell commands, on Unix servers without SFTP too.",
    fields: &[
        SSH[0],
        SSH[1],
        SSH[2],
        SSH[3],
        SSH[4],
        SSH[5],
        SSH[6],
        super::sftp::FOLDER,
        SSH[7],
    ],
    connect: |c| Box::pin(connect(c)),
};

struct Ssh {
    session: SshSession,
    folder: String,
    /// `stat` arguments printing \x01, the mode in hex, size, time, owner, group and name.
    stat: &'static str,
}

const GNU: &str = "stat -c '\x01%f %s %Y %U %G %n'";
const BSD: &str = "stat -f '\x01%Xp %z %m %Su %Sg %N'";

async fn connect(c: Connect) -> Result<Arc<dyn Provider>> {
    let session = SshSession::new(SshConfig::new(&c.values, "")?, c.net);
    let probe = sh("if stat -c %s / >/dev/null 2>&1; then echo gnu; \
                    elif stat -f %z / >/dev/null 2>&1; then echo bsd; fi");
    let out = session
        .run(&probe)
        .await
        .context("The server does not run shell commands")?;
    let stat = match String::from_utf8_lossy(&out).trim() {
        "gnu" => GNU,
        "bsd" => BSD,
        _ => bail!("The server has no usable “stat” command"),
    };
    Ok(Arc::new(Ssh {
        session,
        folder: c.values.get("folder").into(),
        stat,
    }))
}

/// The login shell may be fish or csh; scripts are written for sh.
fn sh(script: &str) -> String {
    format!("sh -c {}", quote(script))
}

/// One record per file from the `stat` formats above. Names may hold anything but \x01.
fn parse(out: &[u8], dir: &str) -> Vec<(Entry, u32, String, String)> {
    let text = String::from_utf8_lossy(out);
    text.split('\x01')
        .filter_map(|record| {
            let record = record.strip_suffix('\n').unwrap_or(record);
            let mut parts = record.splitn(6, ' ');
            let mode = u32::from_str_radix(parts.next()?, 16).ok()?;
            let size = parts.next()?.parse().ok()?;
            let modified = parts.next()?.parse().ok()?;
            let (owner, group) = (parts.next()?.to_string(), parts.next()?.to_string());
            let name = parts.next()?.trim_start_matches("./");
            let folder = mode & 0o170000 == 0o040000;
            let mut e = Entry::new(
                join(dir, name),
                name,
                if folder { Kind::Folder } else { Kind::File },
            );
            e.size = (!folder).then_some(size);
            e.modified = Some(modified);
            e.mode = Some(mode & 0o7777);
            Some((e, mode & 0o170000, owner, group))
        })
        .collect()
}

impl Ssh {
    async fn run(&self, script: &str) -> Result<Vec<u8>> {
        self.session.run(&sh(script)).await
    }

    async fn stat(&self, path: &str) -> Result<(Entry, String, String)> {
        let out = self
            .run(&format!("{} -L -- {}", self.stat, quote(path)))
            .await?;
        let (mut e, _, owner, group) = parse(&out, "")
            .into_iter()
            .next()
            .context("The server sent no file information")?;
        e.id = path.into();
        e.name = path.rsplit('/').next().unwrap_or(path).into();
        Ok((e, owner, group))
    }

    async fn finish_write(&self, result: Result<()>, tmp: &str, path: &str) -> Result<()> {
        let result = match result {
            // A second command: `cat` cannot tell a dropped connection from the end of a file.
            Ok(()) => self
                .run(&format!("mv -f -- {} {}", quote(tmp), quote(path)))
                .await
                .map(drop),
            err => err,
        };
        if result.is_err() {
            let _ = self.run(&format!("rm -rf -- {}", quote(tmp))).await;
        }
        result
    }
}

#[async_trait]
impl Provider for Ssh {
    async fn is_open(&self) -> bool {
        self.session.is_open().await
    }

    async fn start(&self) -> Result<Vec<Entry>> {
        let to = match self.folder.as_str() {
            "" | "~" => String::new(),
            f => match f.strip_prefix("~/") {
                Some(rest) => format!("cd -- {} && ", quote(&format!("./{rest}"))),
                None => format!("cd -- {} && ", quote(f)),
            },
        };
        let out = self.run(&format!("cd && {to}pwd")).await?;
        Ok(trail(String::from_utf8_lossy(&out).trim_end_matches('\n')))
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        // Links are listed a second time, as what they point to.
        let script = format!(
            "cd -- {} && {{ [ -r . ] || {{ echo 'Permission denied' >&2; exit 1; }}; }} && {{ \
             find . -mindepth 1 -maxdepth 1 -exec {stat} {{}} +; \
             find . -mindepth 1 -maxdepth 1 -type l -exec {stat} -L {{}} + 2>/dev/null; true; }}",
            quote(dir),
            stat = self.stat,
        );
        let out = self
            .run(&script)
            .await
            .with_context(|| format!("Cannot open {dir}"))?;
        let mut entries: Vec<Entry> = Vec::new();
        let mut links = std::collections::HashMap::new();
        for (mut e, kind, ..) in parse(&out, dir) {
            if let Some(&i) = links.get(&e.name) {
                e.link = true;
                entries[i] = e;
                continue;
            }
            if kind == 0o120000 {
                e.link = true;
                links.insert(e.name.clone(), entries.len());
            }
            entries.push(e);
        }
        Ok(entries)
    }

    async fn details(&self, e: &Entry) -> Result<Details> {
        let (_, owner, group) = self.stat(&e.id).await?;
        Ok(Details {
            owner: Some(owner),
            group: Some(group),
            can_set_mode: true,
            ..Default::default()
        })
    }

    async fn read(&self, file: &Entry) -> Result<Reader> {
        self.session
            .stream(&sh(&format!("cat -- {}", quote(&file.id))))
            .await
    }

    async fn write(
        &self,
        dir: &str,
        name: &str,
        _size: Option<u64>,
        replace: Option<&Entry>,
        data: Reader,
    ) -> Result<()> {
        let tmp = join(dir, &temp_name(name));
        let mut script = format!("set -C; cat > {}", quote(&tmp));
        if let Some(mode) = replace.and_then(|r| r.mode) {
            script = format!("{script} && chmod -- {mode:o} {}", quote(&tmp));
        }
        let result = self.session.run_with(&sh(&script), data).await;
        self.finish_write(result, &tmp, &join(dir, name))
            .await
            .with_context(|| format!("Cannot write {name}"))
    }

    async fn mkdir(&self, dir: &str, name: &str) -> Result<Entry> {
        let path = join(dir, name);
        self.run(&format!("mkdir -- {}", quote(&path))).await?;
        Ok(self.stat(&path).await?.0)
    }

    async fn remove(&self, e: &Entry) -> Result<()> {
        // `rm` removes a link itself, as long as the path has no trailing slash.
        self.run(&format!("rm -rf -- {}", quote(e.id.trim_end_matches('/'))))
            .await
            .map(drop)
    }

    async fn rename(&self, e: &Entry, name: &str) -> Result<()> {
        let to = quote(&join(parent(&e.id), name));
        let script = format!(
            "if [ -e {to} ] || [ -L {to} ]; then echo 'The name is taken' >&2; exit 1; fi; \
             mv -- {} {to}",
            quote(&e.id)
        );
        self.run(&script).await.map(drop)
    }

    async fn copy(&self, e: &Entry, dir: &str, name: &str, _: Option<&Entry>) -> Result<bool> {
        let tmp = join(dir, &temp_name(name));
        // -H follows only the link the user picked, not the ones inside a folder.
        let result = self
            .run(&format!("cp -pRH -- {} {}", quote(&e.id), quote(&tmp)))
            .await
            .map(drop);
        self.finish_write(result, &tmp, &join(dir, name))
            .await
            .with_context(|| format!("Cannot copy {}", e.name))?;
        Ok(true)
    }

    async fn usage(&self, dir: &Entry, _: &(dyn Fn(Usage) + Send + Sync)) -> Result<Usage> {
        let size = if self.stat == GNU {
            "stat -c %s"
        } else {
            "stat -f %z"
        };
        let script = format!(
            "cd -- {} && find . -type f -exec {size} {{}} + 2>/dev/null | \
             awk '{{ s += $1; n++ }} END {{ printf \"%.0f %d\", s, n }}'",
            quote(&dir.id)
        );
        let out = String::from_utf8(self.run(&script).await?)?;
        let (bytes, files) = out
            .trim()
            .split_once(' ')
            .context("The server sent no size")?;
        Ok(Usage {
            bytes: bytes.parse()?,
            files: files.parse()?,
        })
    }

    async fn set_mode(&self, e: &Entry, mode: u32) -> Result<()> {
        self.run(&format!("chmod -- {mode:o} {}", quote(&e.id)))
            .await
            .map(drop)
    }

    fn has_shell(&self) -> bool {
        true
    }

    async fn shell(&self, cols: u32, rows: u32) -> Result<Shell> {
        self.session.shell(cols, rows).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_with_spaces_and_line_breaks() {
        let out = b"\x0141ed 4096 1700000000 root wheel ./my dir\n\
                    \x0181a4 12 1700000001 igor staff ./a\nb.txt\n\x01junk\n";
        let got = parse(out, "/srv");
        assert_eq!(got.len(), 2);
        assert_eq!(
            (got[0].0.id.as_str(), got[0].0.is_dir()),
            ("/srv/my dir", true)
        );
        assert_eq!(got[0].0.size, None);
        assert_eq!(got[1].0.name, "a\nb.txt");
        assert_eq!((got[1].0.size, got[1].0.mode), (Some(12), Some(0o644)));
        assert_eq!(got[1].2, "igor");
    }
}
