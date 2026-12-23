//! Moving agents up and down the list. Agents list in tmux order, so a move
//! exchanges their windows, or their panes within one window.

use std::collections::HashMap;

use agent_mux_core::host::HostId;
use agent_mux_core::pane::{Pane, PaneId, PaneKey};
use agent_mux_core::tmux::Swap;

use super::edits::{Change, Place};
use super::model::TreeItem;
use super::{App, Effect};

impl App {
    /// Moves the cursor's agent, or those of the range, `count` rows within
    /// their session, stopping at its edges.
    pub(super) fn move_agents(&mut self, up: bool, count: usize) -> Effect {
        let Some(host) = self.current_pane().map(|pane| pane.host) else {
            return Effect::None;
        };
        let places = |app: &Self| -> HashMap<PaneId, Place> {
            let panes = app.panes.values().filter(|pane| pane.host == host);
            panes
                .map(|pane| (pane.pane_id.clone(), Place::of(pane)))
                .collect()
        };
        let before = places(self);
        let mut moved = Vec::new();
        for _ in 0..count {
            let swaps = self.swaps_to_move(up);
            if swaps.is_empty() {
                break;
            }
            for swap in &swaps {
                self.swap_places(host, swap);
            }
            moved.extend(swaps);
            self.refresh_items();
        }
        if moved.is_empty() {
            return Effect::None;
        }
        let mut places = places(self);
        places.retain(|id, place| before.get(id) != Some(place));
        self.edit(
            host,
            Change::Move {
                swaps: moved,
                places,
            },
        );
        Effect::Redraw
    }

    /// The swaps that move the selected rows past the row next to them, or
    /// none when that row is not an agent of the same session.
    fn swaps_to_move(&self, up: bool) -> Vec<Swap> {
        let agent = |index: usize| match self.items.get(index) {
            Some(TreeItem::Pane(key)) => self.panes.get(key),
            _ => None,
        };
        let rows = self.target_indices();
        let (Some(&first), Some(&last)) = (rows.first(), rows.last()) else {
            return Vec::new();
        };
        let next = if up {
            first.checked_sub(1)
        } else {
            Some(last + 1)
        };
        let Some(next) = next.and_then(agent) else {
            return Vec::new();
        };
        // A range over several projects has their headers in it.
        let Some(mut moving) = (first..=last).map(agent).collect::<Option<Vec<&Pane>>>() else {
            return Vec::new();
        };
        if moving.iter().any(|pane| pane.session != next.session) {
            return Vec::new();
        }
        // The nearest row passes first, so the others keep their order.
        if !up {
            moving.reverse();
        }
        let id = |pane: &Pane| pane.pane_id.clone();
        if moving.iter().all(|pane| pane.window == next.window) {
            return moving
                .into_iter()
                .map(|pane| Swap::Panes(id(pane), id(next)))
                .collect();
        }
        if moving.iter().any(|pane| pane.window == next.window) {
            return Vec::new();
        }
        // Agents that share a window move with it, once.
        moving.dedup_by(|a, b| a.window == b.window);
        moving
            .into_iter()
            .map(|pane| Swap::Windows(id(pane), id(next)))
            .collect()
    }

    /// Exchanges two places in the list as tmux will.
    fn swap_places(&mut self, host: HostId, swap: &Swap) {
        let (Swap::Windows(a, b) | Swap::Panes(a, b)) = swap;
        let find = |id: &PaneId| {
            let id = id.clone();
            self.panes.get(&PaneKey { host, id }).cloned()
        };
        let (Some(a), Some(b)) = (find(a), find(b)) else {
            return;
        };
        let mut session: Vec<&mut Pane> = self
            .panes
            .values_mut()
            .filter(|pane| pane.host == host && pane.session == a.session)
            .collect();
        for pane in &mut session {
            match swap {
                Swap::Windows(..) if pane.window == a.window => pane.window.clone_from(&b.window),
                Swap::Windows(..) if pane.window == b.window => pane.window.clone_from(&a.window),
                Swap::Panes(..) if pane.pane_id == a.pane_id => pane.pane.clone_from(&b.pane),
                Swap::Panes(..) if pane.pane_id == b.pane_id => pane.pane.clone_from(&a.pane),
                _ => continue,
            }
        }
        let mut orders: Vec<usize> = session.iter().map(|pane| pane.order).collect();
        orders.sort_unstable();
        let index = |text: &str| text.parse::<u32>().unwrap_or(0);
        session.sort_by_key(|pane| (index(&pane.window), index(&pane.pane)));
        for (pane, order) in session.into_iter().zip(orders) {
            pane.order = order;
        }
    }
}
