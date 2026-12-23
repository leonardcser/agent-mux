//! What each agent is doing, worked out from one listing of tmux to the
//! next: from what its provider reports, or else from whether its screen
//! changes.

use std::collections::HashMap;

use agent_mux_core::pane::{Activity, Pane, PaneId, PaneStatus};
use agent_mux_core::state::Snapshot;
use chrono::{DateTime, Utc};

use crate::scan::Listed;

/// How many listings a busy pane's screen must stay the same before it is
/// no longer busy.
const BUSY_UNCHANGED_POLLS: usize = 3;
/// After a pane is resized, tmux reflows the existing content and the running
/// program repaints itself over the next poll or two. Keep suppressing that
/// churn until the content settles, capped so a genuinely busy pane recovers.
const RESIZE_SETTLE_POLLS: usize = 5;

fn activity_status(
    previous: PaneStatus,
    activity: Activity,
    focused: bool,
    newly_completed: bool,
) -> PaneStatus {
    match activity {
        Activity::Busy => PaneStatus::Busy,
        Activity::Waiting => PaneStatus::Waiting,
        Activity::Inactive if focused => PaneStatus::Idle,
        Activity::Inactive if newly_completed || previous.is_working() || previous.is_unread() => {
            PaneStatus::Unread
        }
        Activity::Inactive => PaneStatus::Idle,
    }
}

/// A pane as the last listings showed it.
#[derive(Debug)]
struct Track {
    pane: Pane,
    /// Listings in a row the screen of a busy pane stayed the same.
    unchanged: usize,
    /// Listings left in which a resize may still change the screen.
    settling: usize,
}

/// Tracks every listed pane from one listing to the next.
#[derive(Debug, Default)]
pub(crate) struct Reconciler {
    tracks: HashMap<PaneId, Track>,
}

impl Reconciler {
    /// Takes up what the last daemon stored, so a restart keeps each pane's
    /// state and the time it changed.
    pub(crate) fn seed(&mut self, snapshot: &Snapshot) {
        for pane in &snapshot.panes {
            self.tracks
                .insert(pane.pane_id.clone(), Track::new(pane.clone()));
        }
    }

    /// Gives every listed pane its status, and forgets the panes that are
    /// gone.
    pub(crate) fn reconcile(&mut self, listed: Vec<Listed>) -> Vec<Pane> {
        let now = Utc::now();
        let mut last = std::mem::take(&mut self.tracks);
        listed
            .into_iter()
            .map(|Listed { mut pane, observed }| {
                let mut track = last.remove(&pane.pane_id).unwrap_or_else(|| {
                    // A new pane did not gain focus or change its size.
                    Track::new(Pane {
                        focused: pane.focused,
                        width: pane.width,
                        height: pane.height,
                        period: now,
                        ..Pane::new(pane.pane_id.clone())
                    })
                });
                track.observe(&mut pane, observed, now);
                self.tracks.insert(pane.pane_id.clone(), track);
                pane
            })
            .collect()
    }
}

impl Track {
    fn new(pane: Pane) -> Self {
        Self {
            pane,
            unchanged: 0,
            settling: 0,
        }
    }

    /// Works out the status of `pane` in this listing, and remembers it for
    /// the next one.
    fn observe(&mut self, pane: &mut Pane, observed: Option<Activity>, now: DateTime<Utc>) {
        let last = &self.pane;
        // A failed capture keeps the last screen.
        if pane.content_hash.is_empty() {
            pane.content_hash.clone_from(&last.content_hash);
        }
        let content_changed = pane.content_hash != last.content_hash;
        let focus_changed = pane.focused != last.focused;
        let resized = (pane.width, pane.height) != (last.width, last.height);

        // A resize triggers a burst of content changes (tmux reflow, then the
        // program's own repaint) spread across several polls. Suppress that
        // burst until the content settles for one poll, bounded by a cap.
        let resize_suppressed = resized || self.settling > 0;
        self.settling = if resized {
            RESIZE_SETTLE_POLLS
        } else if self.settling > 0 && content_changed {
            self.settling - 1
        } else {
            0
        };

        let screen_changed = content_changed && !focus_changed && !resize_suppressed;
        let activity = observed.unwrap_or(if screen_changed {
            Activity::Busy
        } else {
            Activity::Inactive
        });
        if activity == Activity::Busy {
            pane.last_active = Some(now);
            self.unchanged = 0;
        } else {
            pane.last_active = last.last_active;
            self.unchanged += 1;
        }
        // A busy screen may pause for a moment.
        let paused = observed.is_none()
            && last.status == PaneStatus::Busy
            && self.unchanged < BUSY_UNCHANGED_POLLS;
        let newly_completed = pane.completed && !last.completed;
        pane.status = if paused {
            PaneStatus::Busy
        } else {
            activity_status(last.status, activity, pane.focused, newly_completed)
        };
        let changed = pane.status != last.status || newly_completed;
        let still_working = pane.status.is_working() && last.status.is_working();
        pane.period = if changed && !still_working {
            now
        } else {
            last.period
        };
        self.pane = pane.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pane `%1`, as a daemon stored it with `status`.
    fn snapshot(status: PaneStatus, content_hash: &str, focused: bool) -> Snapshot {
        Snapshot {
            panes: vec![Pane {
                status,
                ..screen(content_hash, focused).pane
            }],
            ..Snapshot::default()
        }
    }

    /// A pane whose activity is read from its screen.
    fn screen(content_hash: &str, focused: bool) -> Listed {
        Listed {
            pane: Pane {
                content_hash: content_hash.to_string(),
                focused,
                width: 80,
                height: 24,
                ..Pane::new(PaneId::parse("%1").unwrap())
            },
            observed: None,
        }
    }

    fn sized(content_hash: &str, width: u16) -> Listed {
        let mut listed = screen(content_hash, false);
        listed.pane.width = width;
        listed
    }

    /// A pane whose provider reports its activity.
    fn reported(activity: Activity, focused: bool) -> Listed {
        Listed {
            observed: Some(activity),
            ..screen("same", focused)
        }
    }

    fn completed(focused: bool) -> Listed {
        let mut listed = reported(Activity::Inactive, focused);
        listed.pane.completed = true;
        listed
    }

    fn seeded(status: PaneStatus, content_hash: &str, focused: bool) -> Reconciler {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(status, content_hash, focused));
        reconciler
    }

    fn list(reconciler: &mut Reconciler, listed: Listed) -> Pane {
        reconciler.reconcile(vec![listed]).remove(0)
    }

    #[test]
    fn a_working_period_ignores_output_and_survives_restart() {
        let mut stored = snapshot(PaneStatus::Busy, "one", false);
        let started = DateTime::from_timestamp(100, 0).unwrap();
        stored.panes[0].period = started;
        let mut reconciler = Reconciler::default();
        reconciler.seed(&stored);
        for hash in ["one", "two"] {
            let mut listed = reported(Activity::Busy, false);
            listed.pane.content_hash = hash.into();
            stored.panes = reconciler.reconcile(vec![listed]);
            assert_eq!(stored.panes[0].period, started);
        }

        let mut restarted = Reconciler::default();
        restarted.seed(&stored);
        for activity in [Activity::Waiting, Activity::Busy, Activity::Waiting] {
            let working = list(&mut restarted, reported(activity, false));
            assert_eq!(working.period, started);
        }
        let done = list(&mut restarted, reported(Activity::Inactive, false));
        assert!(done.period > started);
        assert_eq!(done.status, PaneStatus::Unread);
    }

    #[test]
    fn completion_stays_distinct_from_read_state() {
        let mut reconciler = Reconciler::default();
        let mut status = |listed| {
            let pane = list(&mut reconciler, listed);
            (pane.status, pane.completed)
        };
        assert_eq!(status(completed(false)), (PaneStatus::Unread, true));
        assert_eq!(status(completed(true)), (PaneStatus::Idle, true));
        assert_eq!(status(completed(false)), (PaneStatus::Idle, true));
        assert_eq!(
            status(reported(Activity::Busy, false)),
            (PaneStatus::Busy, false)
        );
    }

    #[test]
    fn observed_busy_becoming_idle_marks_unfocused_pane_unread() {
        for (focused, status) in [(false, PaneStatus::Unread), (true, PaneStatus::Idle)] {
            let mut reconciler = seeded(PaneStatus::Busy, "same", focused);
            let pane = list(&mut reconciler, reported(Activity::Inactive, focused));
            assert_eq!(pane.status, status);
        }
    }

    #[test]
    fn observed_idle_preserves_unread_until_focused() {
        let mut reconciler = seeded(PaneStatus::Unread, "same", false);
        let pane = list(&mut reconciler, reported(Activity::Inactive, false));
        assert_eq!(pane.status, PaneStatus::Unread);
        let pane = list(&mut reconciler, reported(Activity::Inactive, true));
        assert_eq!(pane.status, PaneStatus::Idle);
    }

    #[test]
    fn content_change_without_focus_change_marks_busy() {
        for (status, focused) in [(PaneStatus::Unread, false), (PaneStatus::Idle, true)] {
            let mut reconciler = seeded(status, "old", focused);
            let pane = list(&mut reconciler, screen("new", focused));
            assert_eq!(pane.status, PaneStatus::Busy);
        }
    }

    #[test]
    fn focus_change_redraw_preserves_unread_when_focus_moves_away() {
        let mut reconciler = seeded(PaneStatus::Unread, "old", true);
        let pane = list(&mut reconciler, screen("new", false));
        assert_eq!(pane.status, PaneStatus::Unread);
    }

    #[test]
    fn busy_settles_after_three_unchanged_polls() {
        let mut reconciler = seeded(PaneStatus::Busy, "same", false);
        for status in [PaneStatus::Busy, PaneStatus::Busy, PaneStatus::Unread] {
            assert_eq!(list(&mut reconciler, screen("same", false)).status, status);
        }
    }

    #[test]
    fn a_resize_burst_stays_read_until_the_content_settles() {
        let mut reconciler = seeded(PaneStatus::Idle, "old", false);
        // tmux reflows the content at once, and the program repaints itself
        // on a later poll, when the size is already stable.
        for (hash, width) in [("reflow", 120), ("repaint", 120), ("repaint", 120)] {
            let pane = list(&mut reconciler, sized(hash, width));
            assert_eq!(pane.status, PaneStatus::Idle, "{hash}");
        }
        // New output after that is activity.
        let pane = list(&mut reconciler, sized("fresh", 120));
        assert_eq!(pane.status, PaneStatus::Busy);
    }
}
