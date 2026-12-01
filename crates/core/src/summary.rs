//! A checkout's Git summary for the Projects preview: its uncommitted changes
//! and the commits that matter there. A linked worktree lists the commits
//! since the main checkout's branch, the main checkout its recent commits.
//! The daemon of the checkout's host makes it, so it costs another host one
//! round trip.

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::paths::expand_home;

/// A Git command that takes longer is stopped, so a slow repository cannot
/// hold up the next selection.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most commits a summary keeps; the count covers the rest.
const MAX_COMMITS: usize = 50;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub changes: Vec<Change>,
    /// The uncommitted changes to tracked files.
    pub change_stat: Option<Stat>,
    /// Newest first, at most `MAX_COMMITS`.
    pub commits: Vec<Commit>,
    /// All commits since the base, or the commits not pushed when there is no
    /// base.
    pub commit_count: usize,
    /// What the commits since the base change.
    pub commit_stat: Option<Stat>,
}

/// One `git status` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// The two-letter status, such as ` M` or `??`.
    pub code: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub hash: String,
    pub subject: String,
    pub age: String,
    /// On a checkout without a base: not pushed to the upstream.
    pub unpushed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    pub files: u32,
    pub insertions: u32,
    pub deletions: u32,
}

/// The summary of the checkout at `path` on this machine. `base` is the main
/// checkout's branch, for a linked worktree: its commits are the ones since
/// that branch.
pub fn load(path: &str, base: Option<&str>) -> Summary {
    let dir = expand_home(path);
    let git = |args: &[&str]| git(&dir, args);
    let changes = git(&["status", "--porcelain=v1", "-z"])
        .map(|out| parse_status(&out))
        .unwrap_or_default();
    let change_stat = git(&["diff", "--shortstat", "HEAD"]).map(|out| parse_stat(&out));
    let format = "--format=%h%x1f%s%x1f%cr";
    let max = format!("--max-count={MAX_COMMITS}");
    let mut summary = Summary {
        changes,
        change_stat,
        ..Summary::default()
    };
    match base {
        Some(base) => {
            let range = format!("{base}..HEAD");
            summary.commits = git(&["log", format, &max, &range])
                .map(|out| parse_log(&out))
                .unwrap_or_default();
            summary.commit_count = git(&["rev-list", "--count", &range])
                .and_then(|out| out.trim().parse().ok())
                .unwrap_or(summary.commits.len());
            summary.commit_stat = git(&["merge-base", base, "HEAD"])
                .and_then(|fork| git(&["diff", "--shortstat", fork.trim(), "HEAD"]))
                .map(|out| parse_stat(&out));
        }
        None => {
            summary.commits = git(&["log", format, &max])
                .map(|out| parse_log(&out))
                .unwrap_or_default();
            let unpushed = git(&["rev-list", &max, "@{upstream}..HEAD"]).unwrap_or_default();
            let unpushed: Vec<&str> = unpushed.lines().collect();
            for commit in &mut summary.commits {
                commit.unpushed = unpushed.iter().any(|full| full.starts_with(&commit.hash));
            }
            summary.commit_count = git(&["rev-list", "--count", "@{upstream}..HEAD"])
                .and_then(|out| out.trim().parse().ok())
                .unwrap_or(0);
        }
    }
    summary
}

/// The output of a Git command in `dir`, or none when it fails or runs past
/// `GIT_TIMEOUT`.
fn git(dir: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut out = String::new();
        stdout.read_to_string(&mut out).map(|_| out)
    });
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    };
    let out = reader.join().ok()?.ok()?;
    status.success().then_some(out)
}

/// Parses `git status --porcelain=v1 -z`. A rename or copy is followed by
/// its source path, which is skipped.
fn parse_status(out: &str) -> Vec<Change> {
    let mut changes = Vec::new();
    let mut entries = out.split('\0').filter(|entry| entry.len() > 3);
    while let Some(entry) = entries.next() {
        let (code, path) = entry.split_at(2);
        if code.starts_with(['R', 'C']) {
            entries.next();
        }
        changes.push(Change {
            code: code.to_string(),
            path: path[1..].to_string(),
        });
    }
    changes
}

/// Parses `git diff --shortstat`, such as
/// ` 3 files changed, 40 insertions(+), 2 deletions(-)`.
fn parse_stat(out: &str) -> Stat {
    let mut stat = Stat::default();
    for part in out.split(',') {
        let mut words = part.split_whitespace();
        let (Some(count), Some(kind)) = (words.next(), words.next()) else {
            continue;
        };
        let Ok(count) = count.parse() else {
            continue;
        };
        if kind.starts_with("file") {
            stat.files = count;
        } else if kind.starts_with("insertion") {
            stat.insertions = count;
        } else if kind.starts_with("deletion") {
            stat.deletions = count;
        }
    }
    stat
}

fn parse_log(out: &str) -> Vec<Commit> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            Some(Commit {
                hash: fields.next()?.to_string(),
                subject: fields.next()?.to_string(),
                age: fields.next()?.to_string(),
                unpushed: false,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::*;

    #[test]
    fn status_keeps_paths_with_spaces_and_skips_rename_sources() {
        let changes = parse_status(" M src/a b.rs\0R  new.rs\0old.rs\0?? notes.txt\0");
        let listed: Vec<_> = changes
            .iter()
            .map(|change| (change.code.as_str(), change.path.as_str()))
            .collect();
        assert_eq!(
            listed,
            [(" M", "src/a b.rs"), ("R ", "new.rs"), ("??", "notes.txt")]
        );
    }

    #[test]
    fn shortstat_reads_each_count() {
        let stat = parse_stat(" 3 files changed, 40 insertions(+), 2 deletions(-)\n");
        assert_eq!(
            stat,
            Stat {
                files: 3,
                insertions: 40,
                deletions: 2
            }
        );
        let only_deleted = parse_stat(" 1 file changed, 5 deletions(-)\n");
        assert_eq!((only_deleted.files, only_deleted.deletions), (1, 5));
        assert_eq!(parse_stat(""), Stat::default());
    }

    fn sh(dir: &Path, script: &str) {
        let status = Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "{script}");
    }

    #[test]
    fn worktree_lists_commits_since_main_and_main_its_unpushed_ones() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        sh(
            root,
            "git init -q -b main origin && cd origin && \
             echo a > a && git add a && git commit -qm first && cd .. && \
             git clone -q origin repo && cd repo && \
             echo b > b && git add b && git commit -qm unpushed && \
             git worktree add -q -b feature ../wt && cd ../wt && \
             printf 'x\\ny\\n' > c && git add c && git commit -qm 'add c' && \
             echo z >> a && echo new > untracked",
        );
        let wt = load(&root.join("wt").to_string_lossy(), Some("main"));
        let subjects: Vec<_> = wt.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, ["add c"]);
        assert_eq!(wt.commit_count, 1);
        assert_eq!(
            wt.commit_stat,
            Some(Stat {
                files: 1,
                insertions: 2,
                deletions: 0
            })
        );
        let codes: Vec<_> = wt.changes.iter().map(|c| c.code.as_str()).collect();
        assert_eq!(codes, [" M", "??"]);
        assert_eq!(wt.change_stat.map(|stat| stat.files), Some(1));

        let main = load(&root.join("repo").to_string_lossy(), None);
        let commits: Vec<_> = main
            .commits
            .iter()
            .map(|c| (c.subject.as_str(), c.unpushed))
            .collect();
        assert_eq!(commits, [("unpushed", true), ("first", false)]);
        assert_eq!(main.commit_count, 1);
        assert!(main.changes.is_empty());
    }
}
