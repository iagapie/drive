//! The copy engine, between folders of the local disk.

use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use drive_core::{
    Entry, Provider, Usage,
    providers::local::{Local, stat},
    transfer::{CancellationToken, Choice, Observer, Summary, Target, copy, stage},
};
use tempfile::TempDir;

#[derive(Default)]
struct Answers {
    choice: Option<Choice>,
    asked: Mutex<Vec<String>>,
    /// Cancels once this many bytes were copied.
    stop: Option<(u64, CancellationToken)>,
}

#[async_trait]
impl Observer for Answers {
    fn progress(&self, _: &str, done: Usage) {
        if let Some((at, cancel)) = &self.stop
            && done.bytes >= *at
        {
            cancel.cancel();
        }
    }
    fn total(&self, _: Usage) {}
    async fn conflict(&self, name: &str, _: bool) -> Option<Choice> {
        self.asked.lock().unwrap().push(name.into());
        self.choice
    }
}

fn local() -> Arc<dyn Provider> {
    Arc::new(Local { trash: false })
}

fn tree(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

/// Every file under a folder with its contents, sorted.
fn contents(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        for e in fs::read_dir(at).unwrap().flatten() {
            if e.path().is_dir() {
                stack.push(e.path());
            } else {
                let name = e
                    .path()
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(format!("{name}={}", fs::read_to_string(e.path()).unwrap()));
            }
        }
    }
    out.sort();
    out
}

async fn run(
    from: &Arc<dyn Provider>,
    to: &Arc<dyn Provider>,
    entries: &[Entry],
    dir: &Path,
    answers: Answers,
) -> (anyhow::Result<Summary>, Arc<Answers>) {
    let path = dir
        .ancestors()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let target = Target {
        provider: to.clone(),
        path: path.into_iter().rev().collect(),
    };
    let cancel = answers
        .stop
        .as_ref()
        .map(|s| s.1.clone())
        .unwrap_or_default();
    let answers = Arc::new(answers);
    (
        copy(from, entries, &target, answers.clone(), cancel).await,
        answers,
    )
}

fn choose(choice: Choice) -> Answers {
    Answers {
        choice: Some(choice),
        ..Default::default()
    }
}

#[tokio::test]
async fn conflicts() {
    let source = tree(&[("d/a.txt", "new"), ("d/b.txt", "b"), ("d/sub/c.txt", "c")]);
    let e = [stat(&source.path().join("d")).unwrap()];
    for (choice, expected) in [
        (
            Choice::Replace,
            &["d/a.txt=new", "d/b.txt=b", "d/old.txt=old", "d/sub/c.txt=c"][..],
        ),
        (Choice::Skip, &["d/a.txt=old", "d/old.txt=old"]),
        (
            Choice::KeepBoth,
            &[
                "d 2/a.txt=new",
                "d 2/b.txt=b",
                "d 2/sub/c.txt=c",
                "d/a.txt=old",
                "d/old.txt=old",
            ],
        ),
    ] {
        let dest = tree(&[("d/a.txt", "old"), ("d/old.txt", "old")]);
        let (summary, _) = run(&local(), &local(), &e, dest.path(), choose(choice)).await;
        assert_eq!(summary.unwrap().failed, []);
        assert_eq!(contents(dest.path()), expected, "{choice:?}");
    }
}

#[tokio::test]
async fn a_file_never_replaces_a_folder() {
    let source = tree(&[("x", "file")]);
    let dest = tree(&[("x/inside.txt", "keep")]);
    let e = [stat(&source.path().join("x")).unwrap()];
    let (summary, _) = run(&local(), &local(), &e, dest.path(), choose(Choice::Replace)).await;
    assert_eq!(summary.unwrap().failed, []);
    assert_eq!(contents(dest.path()), ["x 2=file", "x/inside.txt=keep"]);
}

#[tokio::test]
async fn pasting_in_place_duplicates_without_asking() {
    let dir = tree(&[("a.txt", "a"), ("d/b.txt", "b")]);
    let p = local();
    let e = p.list(dir.path().to_str().unwrap()).await.unwrap();
    let (summary, answers) = run(&p, &p, &e, dir.path(), choose(Choice::Replace)).await;
    assert_eq!(summary.unwrap().done, Usage { bytes: 2, files: 2 });
    assert!(answers.asked.lock().unwrap().is_empty());
    assert_eq!(
        contents(dir.path()),
        ["a 2.txt=a", "a.txt=a", "d 2/b.txt=b", "d/b.txt=b"]
    );
}

#[tokio::test]
async fn refuses_a_folder_into_itself() {
    let dir = tree(&[("d/sub/x", "x")]);
    let p = local();
    let e = [stat(&dir.path().join("d")).unwrap()];
    let (result, _) = run(
        &p,
        &p,
        &e,
        &dir.path().join("d/sub"),
        choose(Choice::Replace),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(contents(dir.path()), ["d/sub/x=x"]);
}

#[tokio::test]
async fn interrupted_copies_leave_the_destination_alone() {
    let source = tree(&[("big", &"x".repeat(5_000_000))]);
    let dest = tree(&[("big", "old")]);
    let mut e = [stat(&source.path().join("big")).unwrap()];

    let stop = Some((1_000_000, CancellationToken::new()));
    let answers = Answers {
        stop,
        ..choose(Choice::Replace)
    };
    let (summary, _) = run(&local(), &local(), &e, dest.path(), answers).await;
    let summary = summary.unwrap();
    assert!(summary.cancelled && summary.done.files == 0 && summary.failed.is_empty());
    assert_eq!(contents(dest.path()), ["big=old"]);

    // The data ends before the size that was announced.
    e[0].size = Some(6_000_000);
    let (summary, _) = run(&local(), &local(), &e, dest.path(), choose(Choice::Replace)).await;
    assert_eq!(summary.unwrap().failed.len(), 1);
    assert_eq!(contents(dest.path()), ["big=old"]);

    // Closing the question cancels.
    let (summary, _) = run(&local(), &local(), &e, dest.path(), Answers::default()).await;
    assert!(summary.unwrap().cancelled);
}

#[cfg(unix)]
#[tokio::test]
async fn links_to_folders_inside_are_reported_not_followed() {
    let source = tree(&[("d/a", "a")]);
    std::os::unix::fs::symlink("..", source.path().join("d/loop")).unwrap();
    let dest = tree(&[]);
    let e = [stat(&source.path().join("d")).unwrap()];
    let (summary, _) = run(&local(), &local(), &e, dest.path(), Answers::default()).await;
    assert_eq!(summary.unwrap().failed[0].0, "loop");
    assert_eq!(contents(dest.path()), ["d/a=a"]);
}

#[tokio::test]
async fn local_files_are_opened_in_place() {
    let dir = tree(&[("a", "a")]);
    let e = [stat(&dir.path().join("a")).unwrap()];
    let p = local();
    let paths = stage(
        &p,
        &e,
        Arc::new(Answers::default()),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(paths.unwrap(), [dir.path().join("a")]);
}
