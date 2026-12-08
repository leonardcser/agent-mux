//! The directories a user can open: the ones opened before, most frecent
//! first, and the ones under the configured roots. Each host keeps its own.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};

use agent_mux_config::FindConfig;
use agent_mux_core::ipc::Places;
use agent_mux_core::paths::expand_home;
use agent_mux_core::store::{self, state_dir};
use anyhow::Result;
use ignore::WalkState;
use serde::{Deserialize, Serialize};

/// How often and how lately a directory was opened.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Visit {
    count: u32,
    /// Seconds since the Unix epoch.
    last: i64,
}

impl Visit {
    /// The visit count, weighted by how long ago the last one was.
    fn score(self, now: i64) -> f64 {
        let age = now.saturating_sub(self.last);
        let weight = if age <= 3_600 {
            4.0
        } else if age <= 86_400 {
            2.0
        } else if age <= 604_800 {
            0.5
        } else {
            0.25
        };
        f64::from(self.count) * weight
    }
}

/// The most directories kept in the history.
const MAX_VISITS: usize = 1_000;

fn visits_path() -> PathBuf {
    state_dir().join("visits.json")
}

/// Counts a visit to `dir`.
pub(crate) fn record(dir: &str) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    store::update(&visits_path(), |visits: &mut BTreeMap<String, Visit>| {
        let visit = visits.entry(dir.to_string()).or_insert(Visit {
            count: 0,
            last: now,
        });
        visit.count = visit.count.saturating_add(1);
        visit.last = now;
        if visits.len() > MAX_VISITS {
            let mut ranked: Vec<(String, Visit)> = std::mem::take(visits).into_iter().collect();
            ranked.sort_by(|(_, a), (_, b)| b.score(now).total_cmp(&a.score(now)));
            ranked.truncate(MAX_VISITS);
            *visits = ranked.into_iter().collect();
        }
    })?;
    Ok(())
}

/// Notices each time tmux attaches a session or switches a client to it, by
/// the session's last attach time, so every way of going to a directory
/// counts as a visit.
pub(crate) struct Attaches {
    /// Attaches before this time, in seconds since the epoch, are not
    /// counted.
    since: u64,
    /// The last attach time seen for each session's directory.
    seen: HashMap<String, u64>,
}

impl Attaches {
    pub(crate) fn new(since: u64) -> Self {
        Self {
            since,
            seen: HashMap::new(),
        }
    }

    /// The directories of the sessions attached since the last call, from
    /// each session's directory and last attach time.
    pub(crate) fn observe(&mut self, sessions: &[(String, u64)]) -> Vec<String> {
        let mut visited = Vec::new();
        for (dir, attached) in sessions {
            let new = match self.seen.get(dir) {
                Some(seen) => attached > seen,
                None => *attached >= self.since,
            };
            if new {
                self.seen.insert(dir.clone(), *attached);
                if !visited.contains(dir) {
                    visited.push(dir.clone());
                }
            }
        }
        visited
    }
}

/// The directories opened before that still exist, most frecent first.
fn recent() -> Vec<String> {
    rank(
        store::load(&visits_path()).unwrap_or_default(),
        chrono::Utc::now().timestamp(),
    )
    .into_iter()
    .filter(|dir| Path::new(dir).is_dir())
    .collect()
}

fn rank(visits: BTreeMap<String, Visit>, now: i64) -> Vec<String> {
    let mut ranked: Vec<(String, Visit)> = visits.into_iter().collect();
    ranked.sort_by(|(a, x), (b, y)| y.score(now).total_cmp(&x.score(now)).then(a.cmp(b)));
    ranked.into_iter().map(|(dir, _)| dir).collect()
}

/// The directories under the roots, or the lines of the configured command.
fn search(config: &FindConfig) -> Vec<String> {
    match &config.source {
        Some(source) => run_source(source),
        None => walk(config),
    }
}

fn run_source(source: &str) -> Vec<String> {
    let Ok(output) = Command::new("sh")
        .args(["-c", source])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let dir = expand_home(line);
            match dir.trim_end_matches('/') {
                "" => "/".to_string(),
                trimmed => trimmed.to_string(),
            }
        })
        .collect()
}

/// Walks the roots as `fd` would, on every core: it skips what Git ignores
/// and `.git` itself, and hidden directories unless the config shows them.
/// The directories come root by root, each in the order of a sorted walk.
fn walk(config: &FindConfig) -> Vec<String> {
    let roots: Vec<PathBuf> = config
        .roots
        .iter()
        .map(|root| PathBuf::from(expand_home(root)))
        .filter(|root| root.is_dir())
        .collect();
    let Some((first, rest)) = roots.split_first() else {
        return Vec::new();
    };
    let mut builder = ignore::WalkBuilder::new(first);
    for root in rest {
        builder.add(root);
    }
    builder
        .max_depth(Some(config.depth))
        .hidden(!config.hidden)
        .follow_links(false)
        .filter_entry(|entry| entry.file_name() != ".git");
    let (tx, rx) = mpsc::channel();
    builder.build_parallel().run(|| {
        let tx = tx.clone();
        Box::new(move |entry| {
            if let Ok(entry) = entry
                && entry.file_type().is_some_and(|kind| kind.is_dir())
            {
                let _ = tx.send(entry.into_path());
            }
            WalkState::Continue
        })
    });
    drop(tx);
    let root_of = |dir: &Path| roots.iter().position(|root| dir.starts_with(root));
    let mut dirs: Vec<(Option<usize>, PathBuf)> =
        rx.into_iter().map(|dir| (root_of(&dir), dir)).collect();
    // Paths compare by their components, as a sorted walk visits them.
    dirs.sort_unstable();
    dirs.into_iter()
        .map(|(_, dir)| dir.to_string_lossy().into_owned())
        .collect()
}

/// The daemon's last search, shared by the requests that ask for places.
#[derive(Clone, Default)]
pub(crate) struct Cache {
    state: Arc<Mutex<CacheState>>,
}

#[derive(Default)]
struct CacheState {
    found: Option<Vec<String>>,
    /// The requests that wait for the search that runs, if one does.
    waiting: Option<Vec<mpsc::Sender<Vec<String>>>>,
}

impl Cache {
    /// Hands `deliver` the places to offer: at once from the last search,
    /// then from a new one, so a directory made since shows up. A request
    /// made while a search runs waits for that one. It hands nothing twice.
    pub(crate) fn places(&self, config: &FindConfig, mut deliver: impl FnMut(Places)) {
        let (tx, rx) = mpsc::channel();
        let last = {
            let mut state = self.state.lock().unwrap();
            match &mut state.waiting {
                Some(waiting) => waiting.push(tx),
                None => {
                    state.waiting = Some(vec![tx]);
                    let cache = self.clone();
                    let config = config.clone();
                    std::thread::spawn(move || cache.store(search(&config)));
                }
            }
            state.found.clone()
        };
        if let Some(found) = &last {
            deliver(merge(recent(), found.clone()));
        }
        if let Ok(found) = rx.recv()
            && last.as_ref() != Some(&found)
        {
            deliver(merge(recent(), found));
        }
    }

    fn store(&self, found: Vec<String>) {
        let mut state = self.state.lock().unwrap();
        for waiting in state.waiting.take().unwrap_or_default() {
            let _ = waiting.send(found.clone());
        }
        state.found = Some(found);
    }
}

fn merge(recent: Vec<String>, found: Vec<String>) -> Places {
    let seen: HashSet<&str> = recent.iter().map(String::as_str).collect();
    let found = found
        .into_iter()
        .filter(|dir| !seen.contains(dir.as_str()))
        .collect();
    Places { recent, found }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_directories_rank_by_count_weighted_by_age() {
        let now = 10_000_000;
        let visits = BTreeMap::from([
            (
                "/often-long-ago".to_string(),
                Visit {
                    count: 20,
                    last: now - 2_000_000,
                },
            ),
            (
                "/once-now".to_string(),
                Visit {
                    count: 1,
                    last: now,
                },
            ),
            (
                "/twice-today".to_string(),
                Visit {
                    count: 3,
                    last: now - 7_200,
                },
            ),
        ]);
        assert_eq!(
            rank(visits, now),
            ["/twice-today", "/often-long-ago", "/once-now"]
        );
    }

    #[test]
    fn each_new_attach_of_a_session_counts_once() {
        let mut attaches = Attaches::new(100);
        let listing = |at: u64| vec![("/a".to_string(), at), ("/b".to_string(), 50)];
        // Before the daemon started: not counted.
        assert!(attaches.observe(&listing(90)).is_empty());
        assert_eq!(attaches.observe(&listing(100)), ["/a"]);
        assert_eq!(attaches.observe(&listing(120)), ["/a"]);
        assert!(attaches.observe(&listing(120)).is_empty());
        assert_eq!(attaches.observe(&listing(130)), ["/a"]);
    }

    #[test]
    fn found_directories_skip_the_recent_ones() {
        let places = merge(
            vec!["/b".to_string()],
            vec!["/a".to_string(), "/b".to_string(), "/c".to_string()],
        );
        assert_eq!(places.recent, ["/b"]);
        assert_eq!(places.found, ["/a", "/c"]);
    }

    #[test]
    fn the_walk_skips_ignored_hidden_and_git_directories_and_stops_at_its_depth() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        for dir in [
            "repo/.git",
            "repo/src/deep/deeper",
            "repo/target",
            "notes/.hidden",
        ] {
            std::fs::create_dir_all(root_path.join(dir)).unwrap();
        }
        std::fs::write(root_path.join("repo/.gitignore"), "target/\n").unwrap();
        let config = FindConfig {
            roots: vec![root_path.to_string_lossy().into_owned()],
            depth: 3,
            hidden: false,
            source: None,
        };
        let relative: Vec<String> = walk(&config)
            .iter()
            .map(|dir| {
                Path::new(dir)
                    .strip_prefix(&root_path)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(relative, ["", "notes", "repo", "repo/src", "repo/src/deep"]);
        let hidden = FindConfig {
            hidden: true,
            ..config
        };
        assert!(
            walk(&hidden)
                .iter()
                .any(|dir| dir.ends_with("notes/.hidden"))
        );
    }

    #[test]
    fn a_request_gets_the_last_search_at_once_and_a_new_one_with_new_directories() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let config = FindConfig {
            roots: vec![root_path.to_string_lossy().into_owned()],
            depth: 1,
            hidden: false,
            source: None,
        };
        let cache = Cache::default();
        let request = || {
            let mut answers = Vec::new();
            cache.places(&config, |places| answers.push(places.found));
            answers
        };
        let root = root_path.to_string_lossy().into_owned();
        let new = root_path.join("new").to_string_lossy().into_owned();
        // The first search answers once, and so does one that finds nothing new.
        assert_eq!(request(), [vec![root.clone()]]);
        assert_eq!(request(), [vec![root.clone()]]);
        std::fs::create_dir(root_path.join("new")).unwrap();
        assert_eq!(request(), [vec![root.clone()], vec![root, new]]);
    }

    /// Times the walk: `cargo test --release -p agent-mux-daemon bench_walk
    /// -- --ignored --nocapture`. It walks a made-up tree of 200 Git
    /// repositories, or the roots in `AGENT_MUX_BENCH_ROOTS`, separated by
    /// `:`.
    #[test]
    #[ignore = "benchmark"]
    fn bench_walk() {
        let made = tempfile::tempdir().unwrap();
        let roots = match std::env::var("AGENT_MUX_BENCH_ROOTS") {
            Ok(roots) => roots.split(':').map(str::to_string).collect(),
            Err(_) => {
                for repo in 0..200 {
                    let repo = made.path().join(format!("repo-{repo}"));
                    for dir in 0..20 {
                        for sub in 0..8 {
                            let path = repo.join(format!("src/mod-{dir}/part-{sub}"));
                            std::fs::create_dir_all(&path).unwrap();
                            std::fs::write(path.join("lib.rs"), "").unwrap();
                        }
                        std::fs::create_dir_all(repo.join(format!("target/debug/{dir}"))).unwrap();
                    }
                    std::fs::create_dir_all(repo.join(".git/objects")).unwrap();
                    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
                }
                vec![made.path().to_string_lossy().into_owned()]
            }
        };
        let config = FindConfig {
            roots,
            depth: 6,
            hidden: true,
            source: None,
        };
        let mut times = Vec::new();
        let mut found = 0;
        for _ in 0..7 {
            let start = std::time::Instant::now();
            found = walk(&config).len();
            times.push(start.elapsed());
        }
        times.sort();
        println!(
            "walk: {found} directories, median {:?}, best {:?}",
            times[3], times[0]
        );
    }

    #[test]
    fn a_source_command_lists_one_directory_per_line() {
        assert_eq!(
            run_source("printf '/a/\\n\\n  /b  \\n/\\n'"),
            ["/a", "/b", "/"]
        );
    }
}
