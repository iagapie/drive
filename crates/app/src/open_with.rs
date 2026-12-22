//! The applications that can open a file.

use std::path::PathBuf;

use anyhow::Result;

#[derive(Clone)]
pub struct Application {
    pub name: String,
    #[allow(dead_code)]
    path: PathBuf,
}

pub use system::applications;

impl Application {
    pub fn open(&self, files: &[PathBuf]) -> Result<()> {
        system::open(self, files)
    }
}

#[cfg(target_os = "macos")]
mod system {
    use anyhow::{Result, bail};
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;
    use objc2_uniform_type_identifiers::UTType;

    use super::*;

    /// Those that say they open files named like this, the default one first.
    pub fn applications(name: &str) -> Vec<Application> {
        let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
        let kind = UTType::typeWithFilenameExtension(&NSString::from_str(ext))
            .or_else(|| UTType::typeWithIdentifier(&NSString::from_str("public.plain-text")));
        let Some(kind) = kind else { return vec![] };
        let workspace = NSWorkspace::sharedWorkspace();
        let default = workspace.URLForApplicationToOpenContentType(&kind);
        let all = workspace.URLsForApplicationsToOpenContentType(&kind);
        let paths = default
            .iter()
            .map(|url| url.path())
            .chain(all.iter().map(|url| url.path()));
        let mut out: Vec<Application> = Vec::new();
        for path in paths.flatten() {
            let path = PathBuf::from(path.to_string());
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            // The same app is often there more than once: other versions, build folders.
            if out.iter().all(|a| a.name != name) {
                out.push(Application { name, path });
            }
        }
        if out.len() > 2 {
            out[1..].sort_by_key(|a| a.name.to_lowercase());
        }
        out
    }

    pub fn open(app: &Application, files: &[PathBuf]) -> Result<()> {
        let status = std::process::Command::new("/usr/bin/open")
            .arg("-a")
            .arg(&app.path)
            .args(files)
            .status()?;
        if !status.success() {
            bail!("{} did not open", app.name)
        }
        Ok(())
    }
}

#[cfg(windows)]
mod system {
    use anyhow::Context;

    use super::*;

    /// Windows has a dialog of its own for this.
    pub fn applications(_: &str) -> Vec<Application> {
        vec![Application {
            name: "Choose an app…".into(),
            path: PathBuf::new(),
        }]
    }

    pub fn open(_: &Application, files: &[PathBuf]) -> Result<()> {
        for file in files {
            std::process::Command::new("rundll32.exe")
                .args(["shell32.dll,OpenAs_RunDLL"])
                .arg(file)
                .spawn()
                .context("Windows could not show the list of apps")?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::{collections::HashSet, path::Path};

    use anyhow::Context;

    use super::*;

    /// Installed applications that list the type of the file in their `.desktop` file.
    pub fn applications(name: &str) -> Vec<Application> {
        let mime = mime_guess::from_path(name).first_or_text_plain();
        let data = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
        let data = if data.is_empty() {
            "/usr/local/share:/usr/share".into()
        } else {
            data
        };
        let dirs = dirs::data_dir()
            .into_iter()
            .chain(std::env::split_paths(&data));
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        for dir in dirs {
            let Ok(files) = dir.join("applications").read_dir() else {
                continue;
            };
            for file in files.flatten() {
                // A file in the user's folder replaces the system's of the same name.
                if !seen.insert(file.file_name()) {
                    continue;
                }
                let text = std::fs::read_to_string(file.path()).unwrap_or_default();
                if let Some(name) = matches(&text, mime.essence_str()) {
                    out.push(Application {
                        name,
                        path: file.path(),
                    });
                }
            }
        }
        out.sort_by_key(|a| a.name.to_lowercase());
        out
    }

    /// The name of an application, if it opens files of this type.
    fn matches(desktop: &str, mime: &str) -> Option<String> {
        let entry = desktop.split("\n[").next()?;
        let get = |key: &str| {
            entry
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                .unwrap_or("")
                .trim()
        };
        // Every text editor opens code, which often has a type of its own.
        let fits = |t: &str| t == mime || mime.starts_with("text/") && t == "text/plain";
        let shown = get("NoDisplay") != "true" && get("Hidden") != "true";
        (shown && get("MimeType").split(';').any(fits)).then(|| get("Name").to_string())
    }

    pub fn open(app: &Application, files: &[PathBuf]) -> Result<()> {
        let desktop: &Path = &app.path;
        std::process::Command::new("gio")
            .arg("launch")
            .arg(desktop)
            .args(files)
            .spawn()
            .context("“gio” is needed to open files with another app (package glib2)")?;
        Ok(())
    }

    #[test]
    fn reads_desktop_files() {
        let text = "[Desktop Entry]\nName=Editor\nMimeType=text/plain;image/png;\n\n\
                    [Desktop Action new]\nName=New window\n";
        assert_eq!(matches(text, "image/png").as_deref(), Some("Editor"));
        assert_eq!(matches(text, "text/x-rust").as_deref(), Some("Editor"));
        assert_eq!(matches(text, "video/mp4"), None);
        assert_eq!(
            matches(
                &text.replace("Name=E", "NoDisplay=true\nName=E"),
                "image/png"
            ),
            None
        );
    }
}
