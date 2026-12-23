//! The Git state of the directories agents work in: which checkout and
//! project holds each one, its branch, and whether it has changes.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use agent_mux_core::pane::Pane;
use agent_mux_core::paths::{clean_path, shorten_home};
use agent_mux_core::state::{CachedProject, CachedWorktree};

/// Whether each checked path has changes. `None` when `git status` failed,
/// so the last known value stays.
pub(crate) type DirtyChecks = HashMap<String, Option<bool>>;

/// Locates every pane and checks its checkout and project for changes.
pub(crate) fn inspect_panes(panes: &mut [Pane]) {
    let _g = smelt_perf::perf::begin("git.inspect_panes");
    locate_panes(panes);
    let dirty = dirty_checks(panes);
    for pane in panes {
        apply_dirty(pane, &dirty);
    }
}

/// Gives a pane what the checks found. A failed check keeps what is there.
pub(crate) fn apply_dirty(pane: &mut Pane, dirty: &DirtyChecks) {
    if let Some(Some(value)) = dirty.get(&pane.checkout) {
        pane.git_dirty = *value;
    }
    if let Some(Some(value)) = dirty.get(&pane.project_root) {
        pane.project_dirty = *value;
    }
}

/// Checks the checkout and project of every pane for changes, once each.
pub(crate) fn dirty_checks(panes: &[Pane]) -> DirtyChecks {
    let mut dirty = HashMap::new();
    for pane in panes {
        for path in [&pane.checkout, &pane.project_root] {
            dirty.entry(path.clone()).or_insert_with(|| git_dirty(path));
        }
    }
    dirty
}

/// Gives every pane its checkout, project and branches, from the files in
/// `.git` alone: it runs no `git` command.
pub(crate) fn locate_panes(panes: &mut [Pane]) {
    let _g = smelt_perf::perf::begin("git.locate_panes");
    let mut located: HashMap<String, Location> = HashMap::new();
    for pane in panes.iter() {
        located.entry(pane.path.clone()).or_insert_with(|| {
            let (checkout, project_root) = locate(&pane.path);
            Location {
                short_path: shorten(&pane.path),
                project_short: shorten(&project_root),
                project_branch: git_branch(&project_root),
                project_root,
                git_branch: git_branch(&checkout),
                checkout,
            }
        });
    }
    smelt_perf::perf::record_value("git.unique_paths", located.len() as u64);
    for pane in panes.iter_mut() {
        if let Some(location) = located.get(&pane.path) {
            pane.short_path = location.short_path.clone();
            pane.checkout = location.checkout.clone();
            pane.project_root = location.project_root.clone();
            pane.project_short = location.project_short.clone();
            pane.git_branch = location.git_branch.clone();
            pane.project_branch = location.project_branch.clone();
        }
    }
}

/// Where a directory is in Git.
struct Location {
    short_path: String,
    checkout: String,
    project_root: String,
    project_short: String,
    git_branch: String,
    project_branch: String,
}

/// The checkout that holds `dir`, and the main checkout of its project. Both
/// are `dir` outside Git.
pub(crate) fn locate(dir: &str) -> (String, String) {
    let checkout = checkout_root(dir);
    let root = project_root(&checkout);
    (checkout, root)
}

/// Whether `dir` is a git working tree root a project can be listed under.
pub(crate) fn is_git_root(dir: &str) -> bool {
    resolve_git_dir(dir).is_some()
}

/// Branch, dirtiness and upstream distance of one checkout. `dirty` holds
/// the checks already made, so each path runs `git status` once.
fn checkout_status(path: &str, branch: String, dirty: &mut DirtyChecks) -> CachedWorktree {
    let _g = smelt_perf::perf::begin("git.checkout_status");
    let (ahead, behind) = upstream_distance(path).unwrap_or_default();
    CachedWorktree {
        path: path.to_string(),
        branch,
        dirty: dirty
            .entry(path.to_string())
            .or_insert_with(|| git_dirty(path))
            .unwrap_or(false),
        ahead,
        behind,
    }
}

/// A project with every checkout, including ones without sessions. A folder
/// outside Git is a project with one checkout and no branch.
pub(crate) fn project(root: &str, dirty: &mut DirtyChecks) -> CachedProject {
    let mut worktrees: Vec<CachedWorktree> = worktrees(root)
        .into_iter()
        .map(|worktree| checkout_status(&worktree.path, worktree.branch, dirty))
        .collect();
    if worktrees.is_empty() {
        worktrees.push(checkout_status(root, git_branch(root), dirty));
    }
    CachedProject {
        root: root.to_string(),
        short: shorten(root),
        worktrees,
        ..CachedProject::default()
    }
}

/// A checkout of a project: the main one or a linked worktree.
struct Worktree {
    path: String,
    /// Branch name, or `detached`.
    branch: String,
}

/// The checkouts of the project at `root`, main checkout first.
fn worktrees(root: &str) -> Vec<Worktree> {
    let output = Command::new("git")
        .args(["--no-optional-locks", "worktree", "list", "--porcelain"])
        .current_dir(root)
        .output();
    match output {
        Ok(output) if output.status.success() => {
            parse_worktrees(&String::from_utf8_lossy(&output.stdout), root)
        }
        _ => Vec::new(),
    }
}

/// Parses `git worktree list --porcelain`. The first entry is the main
/// checkout, which is `root`: in a submodule, git lists its git directory
/// there instead.
fn parse_worktrees(porcelain: &str, root: &str) -> Vec<Worktree> {
    porcelain
        .split("\n\n")
        .enumerate()
        .filter_map(|(index, block)| {
            let mut path = None;
            let mut branch = "detached";
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("worktree ") {
                    path = Some(value);
                } else if let Some(value) = line.strip_prefix("branch ") {
                    branch = value.strip_prefix("refs/heads/").unwrap_or(value);
                } else if line == "bare" || line.starts_with("prunable") {
                    return None;
                }
            }
            let path = path?;
            Some(Worktree {
                path: if index == 0 { root } else { path }.to_string(),
                branch: branch.to_string(),
            })
        })
        .collect()
}

/// How many commits the checkout at `dir` is ahead of and behind its
/// upstream.
fn upstream_distance(dir: &str) -> Option<(u32, u32)> {
    let output = Command::new("git")
        .args([
            "--no-optional-locks",
            "rev-list",
            "--left-right",
            "--count",
            "HEAD...@{upstream}",
        ])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut counts = text.split_whitespace().map(|n| n.parse::<u32>().ok());
    Some((counts.next()??, counts.next()??))
}

/// The last component of `path`, or the whole of it shortened with `~` when
/// it has none.
fn shorten(path: &str) -> String {
    match Path::new(path).file_name().and_then(|name| name.to_str()) {
        Some(name) => name.to_string(),
        None => shorten_home(path),
    }
}

/// The checkout that contains `dir`: its nearest directory with `.git`, or
/// `dir` itself outside Git.
fn checkout_root(dir: &str) -> String {
    Path::new(dir)
        .ancestors()
        .find(|ancestor| fs::symlink_metadata(ancestor.join(".git")).is_ok())
        .map_or_else(
            || dir.to_string(),
            |root| root.to_string_lossy().to_string(),
        )
}

/// The main checkout of the checkout at `dir`. A linked worktree's git
/// directory has a `commondir` file that points to the main `.git`; any
/// other checkout, a submodule included, is its own main checkout.
fn project_root(dir: &str) -> String {
    let main = resolve_git_dir(dir).and_then(|gitdir| {
        let common = fs::read_to_string(gitdir.join("commondir")).ok()?;
        let common = clean_path(&gitdir.join(common.trim()));
        if common.file_name()? != ".git" {
            return None;
        }
        Some(common.parent()?.to_string_lossy().to_string())
    });
    main.unwrap_or_else(|| dir.to_string())
}

/// The git directory of the checkout at `dir`, following a `.git` file.
fn resolve_git_dir(dir: &str) -> Option<PathBuf> {
    let git_path = Path::new(dir).join(".git");
    let meta = fs::symlink_metadata(&git_path).ok()?;
    if meta.is_dir() {
        return Some(git_path);
    }
    let data = fs::read_to_string(&git_path).ok()?;
    let gitdir = data.trim().strip_prefix("gitdir:")?.trim();
    let mut p = PathBuf::from(gitdir);
    if !p.is_absolute() {
        p = Path::new(dir).join(p);
    }
    Some(clean_path(&p))
}

/// The branch the checkout at `dir` has checked out, or the start of its
/// commit when detached. Empty outside Git.
fn git_branch(dir: &str) -> String {
    let _g = smelt_perf::perf::begin("git.branch");
    let Some(gitdir) = resolve_git_dir(dir) else {
        return String::new();
    };
    let Ok(data) = fs::read_to_string(gitdir.join("HEAD")) else {
        return String::new();
    };
    let head = data.trim();
    if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
        return branch.to_string();
    }
    if head.len() >= 8 {
        head[..8].to_string()
    } else {
        head.to_string()
    }
}

/// Whether the checkout at `dir` has changes, untracked files included.
fn git_dirty(dir: &str) -> Option<bool> {
    let _g = smelt_perf::perf::begin("git.dirty");
    if resolve_git_dir(dir).is_none() {
        return Some(false);
    }
    let _g = smelt_perf::perf::begin("git.status");
    let output = Command::new("git")
        .args(["--no-optional-locks", "status", "--porcelain"])
        .current_dir(dir)
        .output()
        .ok()?;
    output.status.success().then_some(!output.stdout.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_mux_core::pane::PaneId;

    fn git(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn dirty_status_tracks_changes_without_index_updates() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo)?;
        git(&repo, &["init"]);
        fs::write(repo.join("tracked"), "original")?;
        git(&repo, &["add", "tracked"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "initial",
            ],
        );
        let path = repo.to_str().unwrap();
        let mut panes = vec![Pane {
            path: path.to_string(),
            ..Pane::new(PaneId::parse("%1").unwrap())
        }];
        let index_mtime = fs::metadata(repo.join(".git/index"))?.modified()?;
        for (file, contents, dirty) in [
            ("tracked", Some("original"), false),
            ("tracked", Some("modified"), true),
            ("tracked", Some("original"), false),
            ("untracked", Some("new"), true),
            ("untracked", None, false),
        ] {
            if let Some(contents) = contents {
                fs::write(repo.join(file), contents)?;
            } else {
                fs::remove_file(repo.join(file))?;
            }
            inspect_panes(&mut panes);
            assert_eq!(panes[0].git_dirty, dirty);
            assert_eq!(panes[0].project_dirty, dirty);
            assert_eq!(
                fs::metadata(repo.join(".git/index"))?.modified()?,
                index_mtime
            );
        }
        Ok(())
    }

    #[test]
    fn project_metadata_tracks_checkouts_without_sessions() -> std::io::Result<()> {
        let temporary = tempfile::tempdir()?;
        // Git reports resolved paths, as tmux does; the temporary directory may be a symlink.
        let base = temporary.path().canonicalize()?;
        let repo = base.join("repo");
        let linked = repo.join(".worktrees/feature with spaces");
        fs::create_dir(&repo)?;
        git(&repo, &["init", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        git(
            &repo,
            &["worktree", "add", "-b", "feature", linked.to_str().unwrap()],
        );
        fs::write(repo.join(".gitignore"), ".worktrees/\n.gitignore\n")?;
        fs::write(linked.join("untracked"), "new")?;
        let metadata = project(repo.to_str().unwrap(), &mut HashMap::new());
        assert_eq!(metadata.worktrees.len(), 2);
        assert_eq!(metadata.worktrees[0].branch, "main");
        assert!(!metadata.worktrees[0].dirty);
        assert_eq!(metadata.worktrees[1].path, linked.to_str().unwrap());
        assert_eq!(metadata.worktrees[1].branch, "feature");
        assert!(metadata.worktrees[1].dirty);
        git(
            &repo,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        assert_eq!(
            project(repo.to_str().unwrap(), &mut HashMap::new())
                .worktrees
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn panes_resolve_their_checkout_from_any_subdirectory() -> std::io::Result<()> {
        let temporary = tempfile::tempdir()?;
        // Git reports resolved paths, as tmux does; the temporary directory may be a symlink.
        let base = temporary.path().canonicalize()?;
        let repo = base.join("repo");
        let linked = repo.join(".worktrees/feature");
        let notes = base.join("notes/deep");
        fs::create_dir_all(repo.join("src"))?;
        fs::create_dir_all(&notes)?;
        git(&repo, &["init", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        git(
            &repo,
            &["worktree", "add", "-b", "feature", linked.to_str().unwrap()],
        );
        fs::create_dir(linked.join("src"))?;
        let path = |dir: &Path| dir.to_str().unwrap().to_string();
        let mut panes: Vec<Pane> = [repo.join("src"), linked.join("src"), notes.clone()]
            .iter()
            .enumerate()
            .map(|(index, dir)| Pane {
                path: path(dir),
                ..Pane::new(PaneId::parse(&format!("%{index}")).unwrap())
            })
            .collect();
        locate_panes(&mut panes);
        let resolved: Vec<_> = panes
            .iter()
            .map(|pane| {
                (
                    pane.checkout.clone(),
                    pane.project_root.clone(),
                    pane.git_branch.clone(),
                )
            })
            .collect();
        assert_eq!(
            resolved,
            [
                (path(&repo), path(&repo), "main".to_string()),
                (path(&linked), path(&repo), "feature".to_string()),
                (path(&notes), path(&notes), String::new()),
            ]
        );
        let folder = project(&path(&notes), &mut HashMap::new());
        assert_eq!(folder.worktrees.len(), 1);
        assert_eq!(folder.worktrees[0].path, path(&notes));
        assert!(folder.worktrees[0].branch.is_empty());
        Ok(())
    }

    #[test]
    fn checkout_status_reports_distance_from_upstream() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let remote = root.path().join("remote.git");
        let repo = root.path().join("repo");
        fs::create_dir_all(&remote)?;
        git(&remote, &["init", "--bare", "--initial-branch=main"]);
        git(
            root.path(),
            &["clone", remote.to_str().unwrap(), repo.to_str().unwrap()],
        );
        let commit = |message: &str| {
            git(
                &repo,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "--allow-empty",
                    "-m",
                    message,
                ],
            )
        };
        commit("first");
        git(&repo, &["push", "-u", "origin", "HEAD:main"]);
        let path = repo.to_str().unwrap();
        let status = &project(path, &mut HashMap::new()).worktrees[0];
        assert_eq!((status.ahead, status.behind, status.dirty), (0, 0, false));
        commit("second");
        commit("third");
        fs::write(repo.join("untracked"), "new")?;
        let metadata = project(path, &mut HashMap::new());
        let status = &metadata.worktrees[0];
        assert_eq!((status.ahead, status.behind, status.dirty), (2, 0, true));
        assert_eq!(metadata.short, "repo");
        Ok(())
    }

    #[test]
    fn checkout_without_upstream_has_no_distance() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo)?;
        git(&repo, &["init"]);
        let metadata = project(repo.to_str().unwrap(), &mut HashMap::new());
        let status = &metadata.worktrees[0];
        assert_eq!((status.ahead, status.behind), (0, 0));
        assert!(is_git_root(repo.to_str().unwrap()));
        assert!(!is_git_root(root.path().to_str().unwrap()));
        Ok(())
    }

    #[test]
    fn dirty_status_detects_untracked_files_before_first_commit() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo)?;
        git(&repo, &["init"]);
        fs::write(repo.join("untracked"), "new")?;
        assert_eq!(git_dirty(repo.to_str().unwrap()), Some(true));
        Ok(())
    }

    #[test]
    fn failed_git_status_preserves_dirty_metadata() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        fs::create_dir_all(repo.join(".git"))?;
        let mut panes = vec![Pane {
            path: repo.to_string_lossy().to_string(),
            git_dirty: true,
            project_dirty: true,
            ..Pane::new(PaneId::parse("%1").unwrap())
        }];
        inspect_panes(&mut panes);
        assert!(panes[0].git_dirty);
        assert!(panes[0].project_dirty);
        Ok(())
    }

    #[test]
    fn locating_a_linked_worktree_reads_only_git_files() -> std::io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path();
        let repo = root.join("repo");
        let worktree = root.join("repo-feature");
        let worktree_git_dir = repo.join(".git/worktrees/repo-feature");
        fs::create_dir_all(&worktree_git_dir)?;
        fs::create_dir_all(&worktree)?;
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        fs::write(worktree_git_dir.join("HEAD"), "ref: refs/heads/feature\n")?;
        fs::write(worktree_git_dir.join("commondir"), "../..\n")?;
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", worktree_git_dir.display()),
        )?;

        let mut panes = vec![Pane {
            path: worktree.to_string_lossy().to_string(),
            git_dirty: true,
            project_dirty: true,
            ..Pane::new(PaneId::parse("%1").unwrap())
        }];

        locate_panes(&mut panes);

        assert_eq!(panes[0].short_path, "repo-feature");
        assert_eq!(panes[0].project_root, repo.to_string_lossy());
        assert_eq!(panes[0].project_short, "repo");
        assert_eq!(panes[0].git_branch, "feature");
        assert_eq!(panes[0].project_branch, "main");
        assert!(panes[0].git_dirty);
        assert!(panes[0].project_dirty);

        Ok(())
    }

    #[test]
    fn submodule_is_its_own_project() -> std::io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let module = temporary.path().join("parent/module");
        fs::create_dir_all(temporary.path().join("parent/.git/modules/module"))?;
        fs::create_dir_all(&module)?;
        fs::write(module.join(".git"), "gitdir: ../.git/modules/module\n")?;
        let module = module.to_string_lossy();
        assert_eq!(project_root(&module), module);
        Ok(())
    }

    #[test]
    fn worktree_listing_uses_the_project_root_as_main_checkout() {
        let porcelain = "worktree /parent/.git/modules/module\nHEAD aaa\nbranch refs/heads/main\n";
        let listed = parse_worktrees(porcelain, "/parent/module");
        assert_eq!(listed[0].path, "/parent/module");
    }

    #[test]
    fn worktree_listing_skips_bare_and_prunable_entries() {
        let porcelain = "worktree /repo\nHEAD aaa\nbranch refs/heads/main\n\n\
            worktree /repo-feature\nHEAD bbb\nbranch refs/heads/feat/x\n\n\
            worktree /repo-old\nHEAD ccc\ndetached\n\n\
            worktree /repo-gone\nHEAD ddd\nbranch refs/heads/gone\nprunable gitdir file points to non-existent location\n\n\
            worktree /repo.git\nbare\n";
        let expected: Vec<(&str, &str)> = vec![
            ("/repo", "main"),
            ("/repo-feature", "feat/x"),
            ("/repo-old", "detached"),
        ];
        let listed: Vec<(String, String)> = parse_worktrees(porcelain, "/repo")
            .into_iter()
            .map(|w| (w.path, w.branch))
            .collect();
        assert_eq!(
            listed,
            expected
                .into_iter()
                .map(|(p, b)| (p.to_string(), b.to_string()))
                .collect::<Vec<_>>()
        );
    }
}
