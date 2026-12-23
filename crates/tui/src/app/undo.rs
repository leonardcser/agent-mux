//! Undo and redo of the marks the list puts on agents: stashed, parked and
//! read. Killing an agent or deleting a worktree cannot be taken back, so
//! they are not part of it.

use agent_mux_core::pane::{Pane, PaneKey};
use agent_mux_core::state::UiPaneState;

use super::App;
use super::model::TreeItem;

/// The marks some agents had before one change.
pub(super) type Marks = Vec<(PaneKey, UiPaneState)>;

impl App {
    /// Changes the marks of agents, which undo takes back. A new change
    /// drops what was undone.
    pub(super) fn mark(&mut self, keys: &[PaneKey], change: impl Fn(&mut UiPaneState, &Pane)) {
        let marks = keys
            .iter()
            .filter_map(|key| {
                let mut marks = self.marks(key);
                change(&mut marks, self.panes.get(key)?);
                Some((key.clone(), marks))
            })
            .collect();
        let before = self.put_marks(marks);
        self.undone.clear();
        self.done.push(before);
    }

    /// Puts back the marks of the last change, or redoes the last undone
    /// change. Returns whether there was one to take back.
    pub(super) fn undo(&mut self, redo: bool) -> bool {
        let from = if redo {
            &mut self.undone
        } else {
            &mut self.done
        };
        let Some(mut marks) = from.pop() else {
            return false;
        };
        // Agents that ended since have nothing to take back.
        marks.retain(|(key, _)| self.panes.contains_key(key));
        let first = marks.first().map(|(key, _)| TreeItem::Pane(key.clone()));
        let back = self.put_marks(marks);
        if redo {
            self.done.push(back);
        } else {
            self.undone.push(back);
        }
        if first.is_some() {
            self.place_after_moving(first, false);
        }
        true
    }
}
