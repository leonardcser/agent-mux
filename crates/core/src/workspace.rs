//! Workspaces: this host's tmux sessions, kept as recipes so they outlive the
//! tmux server. The daemon records them while tmux runs. When the server goes
//! away, its sessions become dormant: still listed, and restored one at a
//! time, each pane in its directory running the command that brings its
//! program back. Screen contents are not kept.

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::store::{self, is_default, state_dir};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Workspaces {
    /// The tmux server the live sessions run in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<Server>,
    /// When this machine booted, in seconds since the epoch, as of the last
    /// listing.
    #[serde(default, skip_serializing_if = "is_default")]
    pub boot: u64,
    #[serde(default)]
    pub sessions: Vec<Workspace>,
}

/// One run of a tmux server. Pane and window IDs start again in the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub pid: u32,
    pub started: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub name: String,
    pub path: String,
    /// Not running, because its tmux server went away.
    #[serde(default, skip_serializing_if = "is_default")]
    pub dormant: bool,
    /// When a client last showed it, in seconds since the epoch, else when
    /// agent-mux first saw it.
    #[serde(default)]
    pub used: u64,
    pub windows: Vec<Window>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub index: u32,
    /// The name given to the window; none while tmux names it after its
    /// program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub layout: String,
    #[serde(default, skip_serializing_if = "is_default")]
    pub active: bool,
    pub panes: Vec<PaneRecipe>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneRecipe {
    pub path: String,
    /// The program tmux last showed in the pane.
    pub program: String,
    /// Typed into the pane's shell to bring the program back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub active: bool,
    /// The user stashed the pane's agent, so it comes back stashed.
    #[serde(default, skip_serializing_if = "is_default")]
    pub stashed: bool,
}

/// What tmux runs now.
#[derive(Debug, Default)]
pub struct Listing {
    pub server: Option<Server>,
    pub sessions: Vec<Workspace>,
}

impl Workspaces {
    /// Takes in what tmux runs now, at `now`, and returns whether a new tmux
    /// server started. A session that ends while its server runs was closed,
    /// and is dropped. Sessions of a server that went away become dormant.
    pub fn update(&mut self, live: Listing, now: u64) -> bool {
        let same_server = live.server.is_some() && live.server == self.server;
        let new_server = live.server.is_some() && !same_server;
        let previous = std::mem::take(&mut self.sessions);
        let mut sessions: Vec<Workspace> = live
            .sessions
            .into_iter()
            .map(|mut workspace| {
                let seen = previous.iter().find(|old| old.name == workspace.name);
                workspace.used = workspace.used.max(seen.map_or(now, |old| old.used));
                workspace
            })
            .collect();
        let dormant: Vec<Workspace> = previous
            .into_iter()
            .filter(|old| !sessions.iter().any(|live| live.name == old.name))
            .filter(|old| old.dormant || !same_server)
            .map(|mut old| {
                old.dormant = true;
                old
            })
            .collect();
        sessions.extend(dormant);
        self.sessions = sessions;
        self.server = live.server;
        new_server
    }

    /// Takes in when this machine booted, and returns whether it booted
    /// since the last call. The time read for one boot moves by a second or
    /// so as the clock adjusts, so only a boot a minute later is new.
    pub fn booted(&mut self, boot: u64) -> bool {
        let new = boot > self.boot + 60;
        self.boot = boot;
        new
    }

    pub fn dormant(&self) -> impl Iterator<Item = &Workspace> {
        self.sessions.iter().filter(|workspace| workspace.dormant)
    }

    /// The dormant workspaces to bring back when tmux starts, at `now`: the
    /// ones used in the last `days`, the one used last first.
    pub fn to_restore(&self, now: u64, days: u64) -> Vec<String> {
        let since = now.saturating_sub(days * 24 * 60 * 60);
        let mut recent: Vec<&Workspace> = self
            .dormant()
            .filter(|workspace| days > 0 && workspace.used >= since)
            .collect();
        recent.sort_by_key(|workspace| std::cmp::Reverse(workspace.used));
        recent.into_iter().map(|w| w.name.clone()).collect()
    }

    pub fn get(&self, name: &str) -> Result<&Workspace> {
        self.sessions
            .iter()
            .find(|workspace| workspace.name == name)
            .ok_or_else(|| anyhow!("no workspace {name}"))
    }
}

/// What a client asks of a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// Brings a dormant workspace back and answers with its active pane.
    Restore,
    /// Drops a dormant workspace.
    Forget,
}

fn path() -> PathBuf {
    state_dir().join("workspaces.json")
}

pub fn load() -> Workspaces {
    store::load(&path()).unwrap_or_default()
}

/// Changes the stored workspaces under their lock and returns them after.
pub fn edit<T>(f: impl FnOnce(&mut Workspaces) -> T) -> Result<(Workspaces, T)> {
    store::update(&path(), f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(name: &str) -> Workspace {
        Workspace {
            name: name.to_string(),
            path: "/home/me".to_string(),
            dormant: false,
            used: 0,
            windows: Vec::new(),
        }
    }

    fn server(pid: u32) -> Option<Server> {
        Some(Server { pid, started: 5 })
    }

    #[test]
    fn sessions_closed_while_tmux_runs_go_and_lost_ones_turn_dormant() {
        let mut workspaces = Workspaces::default();
        let live = |names: &[&str], pid| Listing {
            server: server(pid),
            sessions: names.iter().map(|name| workspace(name)).collect(),
        };
        assert!(workspaces.update(live(&["a", "b"], 1), 10));

        // Closing b while the server runs forgets it.
        assert!(!workspaces.update(live(&["a"], 1), 20));
        assert_eq!(workspaces.sessions.len(), 1);

        // The server goes away: a stays, dormant.
        assert!(!workspaces.update(Listing::default(), 30));
        assert_eq!(workspaces.dormant().count(), 1);

        // A new server with another session: a stays dormant beside it.
        assert!(workspaces.update(live(&["main"], 2), 40));
        let state: Vec<_> = workspaces
            .sessions
            .iter()
            .map(|w| (w.name.as_str(), w.dormant))
            .collect();
        assert_eq!(state, [("main", false), ("a", true)]);

        // A live session of the same name takes the dormant one's place.
        assert!(!workspaces.update(live(&["main", "a"], 2), 50));
        assert_eq!(workspaces.dormant().count(), 0);
    }

    #[test]
    fn a_workspace_is_used_when_shown_else_when_first_seen_and_restoring_is_no_use() {
        let mut workspaces = Workspaces::default();
        let mut shown = workspace("shown");
        shown.used = 7;
        let listing = |sessions| Listing {
            server: server(1),
            sessions,
        };
        workspaces.update(listing(vec![shown.clone(), workspace("hidden")]), 5);
        let used = |workspaces: &Workspaces| -> Vec<u64> {
            workspaces.sessions.iter().map(|w| w.used).collect()
        };
        assert_eq!(used(&workspaces), [7, 5]);

        // After a reboot, the restored sessions keep the time they were used.
        workspaces.update(Listing::default(), 100);
        let restored = Listing {
            server: server(2),
            sessions: vec![workspace("shown"), workspace("hidden")],
        };
        workspaces.update(restored, 200);
        assert_eq!(used(&workspaces), [7, 5]);
    }

    #[test]
    fn a_boot_is_new_once_and_clock_jitter_is_the_same_boot() {
        let mut workspaces = Workspaces::default();
        assert!(workspaces.booted(1_000));
        assert!(!workspaces.booted(1_001));
        assert!(!workspaces.booted(999));
        assert!(workspaces.booted(5_000));
    }

    #[test]
    fn tmux_start_restores_the_workspaces_used_in_the_last_days_newest_first() {
        const DAY: u64 = 24 * 60 * 60;
        let now = 30 * DAY;
        let mut workspaces = Workspaces::default();
        for (name, used, dormant) in [
            ("old", now - 15 * DAY, true),
            ("week", now - 7 * DAY, true),
            ("today", now - 60, true),
            ("live", now, false),
        ] {
            let mut workspace = workspace(name);
            workspace.used = used;
            workspace.dormant = dormant;
            workspaces.sessions.push(workspace);
        }
        assert_eq!(workspaces.to_restore(now, 14), ["today", "week"]);
        assert_eq!(workspaces.to_restore(now, 30), ["today", "week", "old"]);
        assert!(workspaces.to_restore(now, 0).is_empty());
    }
}
