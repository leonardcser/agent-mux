//! The status line under the list in a portal session. A portal session
//! has no tmux status line: the host's tmux draws its own on the last row
//! of the portal's pane. The list shows a copy of that row under itself, so
//! it sits above a status line as in any other session, and its previews
//! keep the height of the panes they show.

use std::thread;
use std::time::Duration;

use agent_mux_core::pane::PaneId;
use agent_mux_core::{portal, tmux};

/// How often the copy follows the host's status line.
const REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// The portal pane whose last row is the host's status line.
pub struct StatusLine {
    pane: PaneId,
}

impl StatusLine {
    /// The status line of the portal session that holds the pane `own`, if
    /// it is in one.
    pub fn of(own: &str) -> Option<Self> {
        portal::portal_pane(own).map(|pane| Self { pane })
    }

    /// The status line now, with its colors.
    pub fn read(&self) -> Option<String> {
        let screen =
            tmux::local(["capture-pane", "-p", "-e", "-N", "-t", self.pane.as_str()]).ok()?;
        screen.lines().last().map(str::to_string)
    }

    /// Hands the status line to `read` from time to time, until it returns
    /// false.
    pub fn follow(self, read: impl Fn(String) -> bool + Send + 'static) {
        thread::spawn(move || {
            loop {
                thread::sleep(REFRESH_INTERVAL);
                if let Some(line) = self.read()
                    && !read(line)
                {
                    return;
                }
            }
        });
    }
}
