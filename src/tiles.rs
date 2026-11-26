//! Live tiles: the visible screens of several agents at once, each showing
//! the bottom-left corner of its terminal.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use smelt_term::geometry::Rect;

use crate::agent::PaneId;
use crate::preview::{Preview, Target};

/// Tiles refresh less often than the main preview: they are many and small.
const TILE_INTERVAL: Duration = Duration::from_millis(100);
/// The smallest tile, title line included.
const MIN_TILE_WIDTH: u16 = 30;
const MIN_TILE_HEIGHT: u16 = 7;
/// The shape of a typical agent transcript, in cells.
const IDEAL_TILE_WIDTH: f32 = 80.0;
const IDEAL_TILE_HEIGHT: f32 = 20.0;

/// One live capture per shown pane, sharing a mailbox of the latest frames.
pub struct Tiles {
    previews: HashMap<PaneId, Preview>,
    frames: Arc<Mutex<HashMap<PaneId, String>>>,
    pending: Arc<AtomicBool>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl Tiles {
    /// `notify` runs when new frames wait in the mailbox after a `take`.
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            previews: HashMap::new(),
            frames: Arc::default(),
            pending: Arc::default(),
            notify: Arc::new(notify),
        }
    }

    /// Captures exactly these panes, starting and stopping captures as needed.
    pub fn show(&mut self, panes: &[(PaneId, String)]) {
        self.previews
            .retain(|id, _| panes.iter().any(|(pane, _)| pane == id));
        for (pane_id, session) in panes {
            let preview = self.previews.entry(pane_id.clone()).or_insert_with(|| {
                let frames = self.frames.clone();
                let pending = self.pending.clone();
                let notify = self.notify.clone();
                Preview::new(TILE_INTERVAL, move |target: Target, content| {
                    frames.lock().unwrap().insert(target.pane_id, content);
                    if !pending.swap(true, Ordering::AcqRel) {
                        notify();
                    }
                })
            });
            preview.select(Some(Target {
                pane_id: pane_id.clone(),
                session: session.clone(),
                lines: 0,
                generation: 0,
            }));
        }
    }

    /// The frames that arrived since the last call, by pane.
    pub fn take(&self) -> HashMap<PaneId, String> {
        self.pending.store(false, Ordering::Release);
        std::mem::take(&mut *self.frames.lock().unwrap())
    }
}

/// Where tiles go in an area, in order, and how many did not fit.
#[derive(Debug, PartialEq, Eq)]
pub struct Grid {
    pub tiles: Vec<Rect>,
    pub hidden: usize,
}

/// Lays out `count` tiles in rows and columns, choosing the shape that keeps
/// each tile closest to a typical transcript. The tiles of a short last row
/// share its full width. When not all fit at the smallest size, the grid is
/// full and the rest are hidden.
pub fn grid(count: usize, area: Rect) -> Grid {
    let max_cols = (area.width / MIN_TILE_WIDTH).max(1) as usize;
    let max_rows = (area.height / MIN_TILE_HEIGHT) as usize;
    let shown = count.min(max_cols * max_rows);
    if shown == 0 {
        return Grid {
            tiles: Vec::new(),
            hidden: count,
        };
    }
    let score = |cols: usize| {
        let rows = shown.div_ceil(cols);
        let width = f32::from(area.width) / cols as f32 / IDEAL_TILE_WIDTH;
        let height = f32::from(area.height) / rows as f32 / IDEAL_TILE_HEIGHT;
        width.min(height)
    };
    let cols = (1..=max_cols.min(shown))
        .filter(|cols| shown.div_ceil(*cols) <= max_rows)
        .max_by(|a, b| score(*a).total_cmp(&score(*b)).then(b.cmp(a)))
        .unwrap_or(max_cols);
    let rows = shown.div_ceil(cols);
    let edge = |start: u16, size: u16, parts: usize, i: usize| {
        start + (usize::from(size) * i / parts) as u16
    };
    let tiles = (0..shown)
        .map(|i| {
            let (row, col) = (i / cols, i % cols);
            let parts = cols.min(shown - row * cols);
            let x = edge(area.x, area.width, parts, col);
            let y = edge(area.y, area.height, rows, row);
            Rect::new(
                x,
                y,
                edge(area.x, area.width, parts, col + 1) - x,
                edge(area.y, area.height, rows, row + 1) - y,
            )
        })
        .collect();
    Grid {
        tiles,
        hidden: count - shown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_fills_the_area_with_tiles_of_the_best_shape() {
        let area = Rect::new(1, 5, 160, 40);
        let one = grid(1, area);
        assert_eq!(one.tiles, [area]);
        let two = grid(2, area);
        assert_eq!(
            two.tiles,
            [Rect::new(1, 5, 160, 20), Rect::new(1, 25, 160, 20)]
        );
        let three = grid(3, area);
        assert_eq!(
            three.tiles,
            [
                Rect::new(1, 5, 80, 20),
                Rect::new(81, 5, 80, 20),
                Rect::new(1, 25, 160, 20)
            ]
        );
        let four = grid(4, area);
        assert_eq!(four.tiles.len(), 4);
        assert!(
            four.tiles
                .iter()
                .all(|tile| tile.width == 80 && tile.height == 20)
        );
        for tiles in [two.tiles, three.tiles, four.tiles] {
            let cells: u32 = tiles
                .iter()
                .map(|t| u32::from(t.width) * u32::from(t.height))
                .sum();
            assert_eq!(cells, 160 * 40);
        }
    }

    #[test]
    fn grid_hides_tiles_that_do_not_fit() {
        let grid = grid(20, Rect::new(0, 0, 90, 21));
        assert_eq!((grid.tiles.len(), grid.hidden), (9, 11));
        assert!(
            grid.tiles
                .iter()
                .all(|tile| tile.width == 30 && tile.height == 7)
        );
        let none = super::grid(3, Rect::new(0, 0, 90, 6));
        assert_eq!((none.tiles.len(), none.hidden), (0, 3));
    }
}
