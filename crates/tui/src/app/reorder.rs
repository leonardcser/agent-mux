//! Moving agents up and down the list. Agents list in tmux order, so a move
//! exchanges their windows, or their panes within one window. The list shows
//! a move at once; [`Mover`] makes it in tmux.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use agent_mux_core::host::{Host, HostId};
use agent_mux_core::ipc;
use agent_mux_core::pane::{Pane, PaneId};
use agent_mux_core::tmux::{self, Swap};

use super::model::TreeItem;
use super::{App, Effect};

/// How long quitting waits for moves that tmux has yet to make.
const QUIT_WAIT: Duration = Duration::from_secs(2);

/// Makes moves in tmux one after another: a later move builds on the places
/// the earlier ones left.
pub(super) struct Mover {
    moves: Option<mpsc::Sender<(Host, Vec<Swap>)>>,
    ended: mpsc::Receiver<()>,
}

impl Mover {
    /// `report` gets the result of each move: after the last of a burst, the
    /// revision of the host's first snapshot that has them all, else zero.
    pub(super) fn start(report: impl Fn(HostId, Result<u64, String>) + Send + 'static) -> Self {
        let (moves, queue) = mpsc::channel::<(Host, Vec<Swap>)>();
        let (running, ended) = mpsc::channel();
        thread::spawn(move || {
            let _running = running;
            let mut next = queue.recv().ok();
            while let Some((host, swaps)) = next {
                let swapped = tmux::swap(&host, &swaps);
                let queued = queue.try_recv();
                let revision = match queued {
                    Err(mpsc::TryRecvError::Empty) => ipc::refresh(&host).unwrap_or_default(),
                    _ => 0,
                };
                let result = swapped
                    .map(|()| revision)
                    .map_err(|err| format!("{}: {err:#}", host.name));
                report(host.id, result);
                next = queued.or_else(|_| queue.recv()).ok();
            }
        });
        Self {
            moves: Some(moves),
            ended,
        }
    }
}

impl Drop for Mover {
    fn drop(&mut self) {
        self.moves = None;
        let _ = self.ended.recv_timeout(QUIT_WAIT);
    }
}

impl App {
    /// Moves the cursor's agent, or those of the range, `count` rows within
    /// their session, stopping at its edges.
    pub(super) fn move_agents(&mut self, up: bool, count: usize) -> Effect {
        let Some(host) = self.current_pane().map(|pane| pane.host) else {
            return Effect::None;
        };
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
        let state = &mut self.hosts[usize::from(host.0)];
        if let Some(moves) = self.mover.as_ref().and_then(|mover| mover.moves.as_ref())
            && moves.send((state.host.clone(), moved)).is_ok()
        {
            state.moving += 1;
        }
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
            self.panes
                .values()
                .find(|pane| pane.host == host && pane.pane_id == *id)
                .cloned()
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
            pane.target = format!("{}:{}.{}", pane.session, pane.window, pane.pane);
        }
        let mut orders: Vec<usize> = session.iter().map(|pane| pane.order).collect();
        orders.sort_unstable();
        let index = |text: &str| text.parse::<u32>().unwrap_or(0);
        session.sort_by_key(|pane| (index(&pane.window), index(&pane.pane)));
        for (pane, order) in session.into_iter().zip(orders) {
            pane.order = order;
        }
    }

    /// Takes the result of a move, with the revision of the first snapshot
    /// that has it. Snapshots wait for the moves in progress, and older ones
    /// still have the old order. Returns whether the list changed.
    pub(super) fn finish_move(&mut self, host: HostId, result: Result<u64, String>) -> bool {
        let state = self.host_mut(host);
        state.moving = state.moving.saturating_sub(1);
        let held = (state.moving == 0).then(|| state.held.take()).flatten();
        let failed = result.is_err();
        match result {
            Ok(revision) => state.snapshot_revision = state.snapshot_revision.max(revision),
            Err(err) => {
                // The host's next snapshot shows its order again.
                state.snapshot_generation = 0;
                self.err = Some(err);
            }
        }
        let applied =
            held.is_some_and(|(snapshot, ui_state)| self.apply_snapshot(host, snapshot, ui_state));
        failed || applied
    }
}
