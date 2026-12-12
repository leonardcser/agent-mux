//! Undo and redo of the marks the list puts on agents: stashed, parked and
//! read. Killing an agent or deleting a worktree cannot be taken back, so
//! they are not part of it.

use std::collections::HashMap;

use agent_mux_core::pane::{Pane, PaneKey, PaneStatus};
use chrono::{DateTime, Utc};

use super::App;
use super::commands::read_status;
use super::model::TreeItem;

/// The marks of one agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Marks {
    stashed: bool,
    parked_since: Option<DateTime<Utc>>,
    unread: bool,
}

impl Marks {
    fn of(pane: &Pane) -> Self {
        Self {
            stashed: pane.stashed,
            parked_since: pane.parked_since,
            unread: pane.status.is_unread(),
        }
    }
}

/// The marks some agents had before one change.
pub(super) type Change = Vec<(PaneKey, Marks)>;

/// The marks of every agent, taken before a command that may change them.
pub(super) struct Before(HashMap<PaneKey, Marks>);

impl App {
    pub(super) fn marks_before(&self) -> Before {
        Before(
            self.panes
                .iter()
                .map(|(key, pane)| (key.clone(), Marks::of(pane)))
                .collect(),
        )
    }

    /// Records what a command changed since `before`, to undo it. A new
    /// change drops what was undone.
    pub(super) fn record_change(&mut self, before: Before) {
        let change: Change = before
            .0
            .into_iter()
            .filter(|(key, marks)| {
                self.panes
                    .get(key)
                    .is_some_and(|pane| Marks::of(pane) != *marks)
            })
            .collect();
        if change.is_empty() {
            return;
        }
        self.undone.clear();
        self.done.push(change);
    }

    /// Puts back the marks of the last change, or redoes the last undone
    /// change. Returns whether there was one to take back.
    pub(super) fn undo(&mut self, redo: bool) -> bool {
        let (from, to) = if redo {
            (&mut self.undone, &mut self.done)
        } else {
            (&mut self.done, &mut self.undone)
        };
        let Some(change) = from.pop() else {
            return false;
        };
        // Agents that ended since have nothing to take back.
        let change: Change = change
            .into_iter()
            .filter(|(key, _)| self.panes.contains_key(key))
            .collect();
        let back: Change = change
            .iter()
            .map(|(key, _)| (key.clone(), Marks::of(&self.panes[key])))
            .collect();
        to.push(back);
        let first = change.first().map(|(key, _)| TreeItem::Pane(key.clone()));
        for (key, marks) in change {
            self.put_marks(&key, marks);
        }
        if first.is_some() {
            self.place_after_moving(first, false);
            self.save_state();
        }
        true
    }

    fn put_marks(&mut self, key: &PaneKey, marks: Marks) {
        let pane = self.panes.get_mut(key).expect("listed agent");
        pane.stashed = marks.stashed;
        pane.parked_since = marks.parked_since;
        if pane.status.is_unread() != marks.unread && pane.status != PaneStatus::Busy {
            pane.status = read_status(pane.status, marks.unread);
            self.pending_unread_changes
                .insert(key.clone(), marks.unread);
        }
    }
}
