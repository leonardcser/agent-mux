//! What each agent is doing, worked out from one listing of tmux to the
//! next: from what its provider reports, or else from whether its screen
//! changes.

use std::collections::{HashMap, HashSet};

use agent_mux_core::pane::{Activity, Pane, PaneStatus};
use agent_mux_core::state::{CachedPane, Snapshot};
use chrono::{DateTime, Utc};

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
    if activity == Activity::Busy {
        PaneStatus::Busy
    } else if activity == Activity::Waiting {
        PaneStatus::Waiting
    } else if focused {
        PaneStatus::Idle
    } else if newly_completed || previous.is_working() || previous == PaneStatus::Unread {
        PaneStatus::Unread
    } else {
        PaneStatus::Idle
    }
}

/// What the last listings showed of one pane.
#[derive(Debug, Default)]
struct Track {
    content_hash: Option<String>,
    status: Option<PaneStatus>,
    completed: bool,
    focused: Option<bool>,
    dimensions: Option<(u16, u16)>,
    /// Listings in a row the screen of a busy pane stayed the same.
    unchanged: usize,
    /// Listings left in which a resize may still change the screen.
    settling: usize,
    last_active: Option<DateTime<Utc>>,
    status_changed_at: Option<DateTime<Utc>>,
    park_epoch: Option<DateTime<Utc>>,
}

/// Tracks every listed pane from one listing to the next.
#[derive(Debug, Default)]
pub(crate) struct Reconciler {
    tracks: HashMap<String, Track>,
}

impl Reconciler {
    /// Takes up what the last daemon stored, so a restart keeps each pane's
    /// state and the time it changed.
    pub(crate) fn seed(&mut self, snapshot: &Snapshot) {
        for cached in &snapshot.panes {
            let status_changed_at = cached.status_changed_at.or(cached.last_active);
            self.tracks.insert(
                cached.pane_id.clone(),
                Track {
                    content_hash: (!cached.content_hash.is_empty())
                        .then(|| cached.content_hash.clone()),
                    status: cached.last_status,
                    completed: cached.completed,
                    focused: Some(cached.focused),
                    last_active: cached.last_active,
                    status_changed_at,
                    park_epoch: cached.park_epoch.or(status_changed_at),
                    ..Track::default()
                },
            );
        }
    }

    /// Gives every pane its status, and forgets the panes that are gone.
    pub(crate) fn reconcile(&mut self, panes: &mut [Pane]) {
        let now = Utc::now();
        let listed: HashSet<String> = panes.iter().map(|pane| pane.pane_id.to_string()).collect();
        self.tracks.retain(|id, _| listed.contains(id));
        for pane in panes.iter_mut() {
            let track = self.tracks.entry(pane.pane_id.to_string()).or_default();
            track.observe(pane, now);
        }
    }

    /// Stores in `panes` what the next daemon needs to take up.
    pub(crate) fn apply_to_cache(&self, panes: &mut [CachedPane]) {
        for cached in panes {
            let Some(track) = self.tracks.get(&cached.pane_id) else {
                continue;
            };
            if let Some(hash) = &track.content_hash {
                cached.content_hash = hash.clone();
            }
            if track.status.is_some() {
                cached.last_status = track.status;
            }
            if let Some(active) = track.focused {
                cached.focused = active;
            }
            cached.completed = track.completed;
            cached.status_changed_at = track.status_changed_at;
            cached.park_epoch = track.park_epoch;
            if track.last_active.is_some() {
                cached.last_active = track.last_active;
            }
        }
    }
}

impl Track {
    /// Works out the status of `pane` in this listing.
    fn observe(&mut self, pane: &mut Pane, now: DateTime<Utc>) {
        let previous = self.status.unwrap_or(PaneStatus::Idle);
        let content_changed =
            !pane.content_hash.is_empty() && self.content_hash.as_ref() != Some(&pane.content_hash);
        let focus_changed = self.focused.is_some_and(|active| active != pane.focused);
        let resized = self
            .dimensions
            .is_some_and(|dimensions| dimensions != (pane.width, pane.height));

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

        pane.status = if let Some(observed) = pane.observed {
            if observed == Activity::Busy {
                self.last_active = Some(now);
                self.unchanged = 0;
            }
            let newly_completed = pane.completed && !self.completed;
            activity_status(previous, observed, pane.focused, newly_completed)
        } else {
            let active = content_changed && !focus_changed && !resize_suppressed;
            if active {
                self.last_active = Some(now);
                self.unchanged = 0;
            } else if previous == PaneStatus::Busy {
                self.unchanged += 1;
            }
            if !active && previous == PaneStatus::Busy && self.unchanged < BUSY_UNCHANGED_POLLS {
                PaneStatus::Busy
            } else {
                let activity = if active {
                    Activity::Busy
                } else {
                    Activity::Inactive
                };
                activity_status(previous, activity, pane.focused, false)
            }
        };
        pane.last_active = self.last_active;
        self.record(pane, now);
    }

    /// Remembers `pane` for the next listing, and gives it the times its
    /// status and its waiting period began.
    fn record(&mut self, pane: &mut Pane, now: DateTime<Utc>) {
        let changed = self.status != Some(pane.status) || self.completed != pane.completed;
        let resumed = self.status == Some(PaneStatus::Waiting) && pane.status == PaneStatus::Busy;
        let changed_at = self.status_changed_at.get_or_insert(now);
        if changed {
            *changed_at = now;
        }
        pane.status_changed_at = Some(*changed_at);
        let epoch = self.park_epoch.get_or_insert(now);
        if changed && !resumed {
            *epoch = now;
        }
        pane.park_epoch = Some(*epoch);
        if !pane.content_hash.is_empty() {
            self.content_hash = Some(pane.content_hash.clone());
        }
        self.status = Some(pane.status);
        self.completed = pane.completed;
        self.focused = Some(pane.focused);
        self.dimensions = Some((pane.width, pane.height));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_mux_core::pane::PaneId;
    use agent_mux_core::state::{cache_panes, panes_from_snapshot};

    fn snapshot(status: PaneStatus, content_hash: &str, focused: bool) -> Snapshot {
        Snapshot {
            panes: vec![CachedPane {
                pane_id: "%1".to_string(),
                target: "s:1.1".to_string(),
                content_hash: content_hash.to_string(),
                last_status: Some(status),
                focused,
                ..CachedPane::default()
            }],
            ..Snapshot::default()
        }
    }

    fn pane(content_hash: &str, focused: bool) -> Pane {
        Pane {
            target: "s:1.1".to_string(),
            content_hash: content_hash.to_string(),
            focused,
            width: 80,
            height: 24,
            ..Pane::new(PaneId::parse("%1").unwrap())
        }
    }

    fn pane_with_dims(content_hash: &str, width: u16, height: u16) -> Pane {
        Pane {
            width,
            height,
            ..pane(content_hash, false)
        }
    }

    fn pane_with_observed(content_hash: &str, focused: bool, busy: bool) -> Pane {
        Pane {
            observed: Some(if busy {
                Activity::Busy
            } else {
                Activity::Inactive
            }),
            ..pane(content_hash, focused)
        }
    }

    #[test]
    fn state_change_time_ignores_output_and_survives_restart() {
        let started = DateTime::from_timestamp(100, 0).unwrap();
        let mut initial = snapshot(PaneStatus::Busy, "one", false);
        initial.panes[0].status_changed_at = Some(started);
        let mut reconciler = Reconciler::default();
        reconciler.seed(&initial);
        let mut panes = vec![pane_with_observed("one", false, true)];
        reconciler.reconcile(&mut panes);
        panes[0].content_hash = "two".into();
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status_changed_at, Some(started));

        let mut cached = vec![CachedPane {
            pane_id: "%1".into(),
            ..Default::default()
        }];
        reconciler.apply_to_cache(&mut cached);
        let mut restarted = Reconciler::default();
        restarted.seed(&Snapshot {
            panes: cached,
            ..Default::default()
        });
        restarted.reconcile(&mut panes);
        assert_eq!(panes[0].status_changed_at, Some(started));
        panes[0].observed = Some(Activity::Inactive);
        restarted.reconcile(&mut panes);
        assert!(panes[0].status_changed_at.unwrap() > started);
        assert_eq!(panes[0].status, PaneStatus::Unread);
    }

    #[test]
    fn completion_stays_distinct_from_read_state() {
        let mut reconciler = Reconciler::default();
        let mut panes = vec![pane_with_observed("same", false, false)];
        panes[0].completed = true;
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Unread);
        panes[0].focused = true;
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Idle);
        assert!(panes[0].completed);
        let mut cached = cache_panes(&panes);
        reconciler.apply_to_cache(&mut cached);
        let snapshot = Snapshot {
            panes: cached,
            ..Default::default()
        };
        let restored = panes_from_snapshot(&snapshot);
        assert!(restored[0].completed);
        panes[0].focused = false;
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Idle);
        panes[0].completed = false;
        panes[0].observed = Some(Activity::Busy);
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Busy);
        assert!(!panes[0].completed);
    }

    #[test]
    fn observed_busy_becoming_idle_marks_unfocused_pane_unread() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Busy, "same", false));
        let mut panes = vec![pane_with_observed("same", false, false)];

        reconciler.reconcile(&mut panes);

        assert_eq!(panes[0].status, PaneStatus::Unread);
    }

    #[test]
    fn observed_busy_becoming_idle_stays_read_when_focused() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Busy, "same", true));
        let mut panes = vec![pane_with_observed("same", true, false)];

        reconciler.reconcile(&mut panes);

        assert_eq!(panes[0].status, PaneStatus::Idle);
    }

    #[test]
    fn observed_idle_preserves_unread_until_focused() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Unread, "same", false));

        let mut panes = vec![pane_with_observed("same", false, false)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Unread);

        let mut panes = vec![pane_with_observed("same", true, false)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Idle);
    }

    #[test]
    fn observed_busy_marks_pane_busy() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Idle, "same", false));
        let mut panes = vec![pane_with_observed("same", false, true)];

        reconciler.reconcile(&mut panes);

        assert_eq!(panes[0].status, PaneStatus::Busy);
    }

    #[test]
    fn content_change_without_focus_change_marks_busy() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Unread, "old", false));
        let mut panes = vec![pane("new", false)];

        reconciler.reconcile(&mut panes);

        assert_eq!(panes[0].status, PaneStatus::Busy);
    }

    #[test]
    fn focus_change_redraw_preserves_unread_when_focus_moves_away() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Unread, "old", true));
        let mut panes = vec![pane("new", false)];

        reconciler.reconcile(&mut panes);

        assert_eq!(panes[0].status, PaneStatus::Unread);
    }

    #[test]
    fn busy_settles_after_three_unchanged_polls() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Busy, "same", false));

        for _ in 0..2 {
            let mut panes = vec![pane("same", false)];

            reconciler.reconcile(&mut panes);

            assert_eq!(panes[0].status, PaneStatus::Busy);
        }

        let mut panes = vec![pane("same", false)];

        reconciler.reconcile(&mut panes);

        assert_eq!(panes[0].status, PaneStatus::Unread);
    }

    #[test]
    fn resize_content_reflow_does_not_mark_busy() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Idle, "old", false));
        // A stable poll establishes the baseline dimensions.
        let mut panes = vec![pane_with_dims("old", 80, 24)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Idle);

        // Resize reflows the captured content, changing the hash. This must
        // not be treated as new activity.
        let mut panes = vec![pane_with_dims("new", 120, 24)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Idle);
    }

    #[test]
    fn resize_repaint_burst_across_polls_stays_read() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Idle, "old", false));
        // Baseline poll establishes the dimensions.
        let mut panes = vec![pane_with_dims("old", 80, 24)];
        reconciler.reconcile(&mut panes);

        // Poll where the resize is first observed: tmux reflow changes the hash.
        let mut panes = vec![pane_with_dims("reflow", 120, 24)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Idle);

        // Next poll: the program repaints itself, changing the hash again while
        // the dimensions are already stable. This must still be suppressed.
        let mut panes = vec![pane_with_dims("repaint", 120, 24)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Idle);

        // Content settles.
        let mut panes = vec![pane_with_dims("repaint", 120, 24)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Idle);
    }

    #[test]
    fn content_change_after_resize_settles_marks_busy() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Idle, "old", false));
        // Baseline, resize, then let the content settle over the cap.
        for (hash, w) in [("old", 80), ("reflow", 120), ("done", 120), ("done", 120)] {
            let mut panes = vec![pane_with_dims(hash, w, 24)];
            reconciler.reconcile(&mut panes);
        }

        // Genuine new output after the resize settled must register as activity.
        let mut panes = vec![pane_with_dims("fresh", 120, 24)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Busy);
    }

    #[test]
    fn content_change_at_stable_dimensions_marks_busy() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Idle, "old", false));
        let mut panes = vec![pane_with_dims("old", 80, 24)];
        reconciler.reconcile(&mut panes);

        let mut panes = vec![pane_with_dims("new", 80, 24)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Busy);
    }

    #[test]
    fn content_change_starts_busy_in_focused_pane() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Idle, "old", true));
        let mut panes = vec![pane("new", true)];

        reconciler.reconcile(&mut panes);

        assert_eq!(panes[0].status, PaneStatus::Busy);
    }

    #[test]
    fn waiting_leaves_working_period_but_resuming_keeps_it() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Busy, "same", false));
        let mut panes = vec![pane_with_observed("same", false, true)];
        reconciler.reconcile(&mut panes);
        let busy_epoch = panes[0].park_epoch;

        let mut panes = vec![Pane {
            observed: Some(Activity::Waiting),
            ..pane_with_observed("same", false, false)
        }];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Waiting);
        let waiting_epoch = panes[0].park_epoch;
        assert_ne!(waiting_epoch, busy_epoch);

        let mut panes = vec![pane_with_observed("same", false, true)];
        reconciler.reconcile(&mut panes);
        assert_eq!(panes[0].status, PaneStatus::Busy);
        assert_eq!(panes[0].park_epoch, waiting_epoch);
    }

    #[test]
    fn waiting_becoming_inactive_marks_unfocused_pane_unread() {
        let mut reconciler = Reconciler::default();
        reconciler.seed(&snapshot(PaneStatus::Waiting, "same", false));
        let mut panes = vec![pane_with_observed("same", false, false)];

        reconciler.reconcile(&mut panes);

        assert_eq!(panes[0].status, PaneStatus::Unread);
    }
}
