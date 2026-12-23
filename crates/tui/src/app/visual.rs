//! Visual mode: a range of rows, from the row it began on to the cursor,
//! that commands act on together. The list keeps one section open, so a
//! range stays in the section it began in, and moves stop at its edges.

use agent_mux_config::Builtin;
use agent_mux_core::pane::PaneKey;

use super::model::{CheckoutKey, TreeItem};
use super::{App, Effect};

impl App {
    /// Starts a range on the cursor's agent or checkout, or ends the range.
    pub(super) fn toggle_visual(&mut self) -> Effect {
        if self.visual.take().is_some() {
            return Effect::Redraw;
        }
        match self.items.get(self.cursor) {
            Some(row @ (TreeItem::Pane(_) | TreeItem::Worktree(_))) => {
                self.visual = Some(row.clone());
                Effect::Redraw
            }
            _ => Effect::None,
        }
    }

    /// The rows a range can hold: the rows of its anchor's kind and section,
    /// by their place in the list.
    fn visual_rows(&self, anchor: &TreeItem) -> Vec<usize> {
        let section = self.item_section(anchor);
        self.items
            .iter()
            .enumerate()
            .filter(|(_, row)| same_kind(row, anchor) && self.item_section(row) == section)
            .map(|(index, _)| index)
            .collect()
    }

    /// The places in the list of the rows of the range.
    fn visual_range(&self) -> Vec<usize> {
        let Some(anchor) = &self.visual else {
            return Vec::new();
        };
        let Some(start) = self.items.iter().position(|row| row == anchor) else {
            return Vec::new();
        };
        let (low, high) = (start.min(self.cursor), start.max(self.cursor));
        self.visual_rows(anchor)
            .into_iter()
            .filter(|index| (low..=high).contains(index))
            .collect()
    }

    /// Whether the row at `index` is in the range.
    pub(super) fn in_visual(&self, index: usize) -> bool {
        self.visual.is_some() && self.visual_range().contains(&index)
    }

    /// Ends the range once its anchor is gone or the cursor left its
    /// section, as after the list changed.
    pub(super) fn keep_visual_valid(&mut self) {
        if let Some(anchor) = &self.visual
            && !self.visual_rows(anchor).contains(&self.cursor)
        {
            self.visual = None;
        }
    }

    /// The places in the list of the rows a command acts on: those of the
    /// range, else the cursor's.
    pub(super) fn target_indices(&self) -> Vec<usize> {
        if self.visual.is_some() {
            return self.visual_range();
        }
        vec![self.cursor]
    }

    /// The rows a command acts on.
    fn target_rows(&self) -> Vec<TreeItem> {
        self.target_indices()
            .into_iter()
            .filter_map(|index| self.items.get(index).cloned())
            .collect()
    }

    /// The agents a command acts on.
    pub(super) fn target_panes(&self) -> Vec<PaneKey> {
        self.target_rows()
            .into_iter()
            .filter_map(|row| match row {
                TreeItem::Pane(key) if self.panes.contains_key(&key) => Some(key),
                _ => None,
            })
            .collect()
    }

    /// The checkouts a command acts on.
    pub(super) fn target_checkouts(&self) -> Vec<CheckoutKey> {
        self.target_rows()
            .into_iter()
            .filter_map(|row| match row {
                TreeItem::Worktree(checkout) => Some(checkout),
                _ => None,
            })
            .collect()
    }

    /// Moves the cursor over the range's rows. Returns none for a built-in
    /// that does not move it.
    pub(super) fn move_in_visual(&mut self, builtin: Builtin, count: usize) -> Option<Effect> {
        let anchor = self.visual.as_ref()?;
        let rows = self.visual_rows(anchor);
        let at = rows.iter().position(|&index| index == self.cursor)?;
        let last = rows.len() - 1;
        let half = self.half_page();
        let to = match builtin {
            Builtin::Down => at.saturating_add(count).min(last),
            Builtin::Up => at.saturating_sub(count),
            Builtin::HalfPageDown => at.saturating_add(count * half).min(last),
            Builtin::HalfPageUp => at.saturating_sub(count * half),
            Builtin::First => 0,
            Builtin::Last => last,
            _ => return None,
        };
        self.cursor = rows[to];
        self.preview_gen += 1;
        Some(Effect::Redraw)
    }
}

/// Whether two rows are both agents or both checkouts.
fn same_kind(row: &TreeItem, other: &TreeItem) -> bool {
    matches!(
        (row, other),
        (TreeItem::Pane(_), TreeItem::Pane(_)) | (TreeItem::Worktree(_), TreeItem::Worktree(_))
    )
}
