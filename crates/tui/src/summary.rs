//! The Git summary of the selected checkout, for the Projects preview. One
//! background thread asks the checkout's host for it, and again every few
//! seconds while it stays selected.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use agent_mux_core::host::{Host, HostId};
use agent_mux_core::ipc;
pub use agent_mux_core::summary::{Stat, Summary};

/// How often the selected checkout's summary is loaded again.
const REFRESH: Duration = Duration::from_secs(2);

/// The checkout to summarize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub host: Host,
    pub path: String,
    /// The main checkout's branch, for a linked worktree: its commits are
    /// the ones since that branch.
    pub base: Option<String>,
}

#[derive(Default)]
struct Shared {
    wanted: Option<Request>,
    latest: Option<((HostId, String), Summary)>,
    stopped: bool,
}

/// Loads the summary of the selected checkout in the background.
pub struct Summaries {
    shared: Arc<(Mutex<Shared>, Condvar)>,
}

impl Summaries {
    /// `notify` runs each time a summary is loaded.
    pub fn new(notify: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new((Mutex::new(Shared::default()), Condvar::new()));
        let worker = shared.clone();
        thread::spawn(move || run(&worker, notify));
        Self { shared }
    }

    /// Summarizes this checkout from now on, or none.
    pub fn select(&self, request: Option<Request>) {
        let (lock, wake) = &*self.shared;
        let mut shared = lock.lock().unwrap();
        if shared.wanted != request {
            shared.wanted = request;
            wake.notify_one();
        }
    }

    /// The summary loaded last, by host and checkout path, once.
    pub fn take(&self) -> Option<((HostId, String), Summary)> {
        self.shared.0.lock().unwrap().latest.take()
    }
}

impl Drop for Summaries {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        lock.lock().unwrap().stopped = true;
        wake.notify_one();
    }
}

fn run(shared: &(Mutex<Shared>, Condvar), notify: impl Fn()) {
    let (lock, wake) = shared;
    let mut state = lock.lock().unwrap();
    loop {
        state = wake
            .wait_while(state, |s| s.wanted.is_none() && !s.stopped)
            .unwrap();
        if state.stopped {
            return;
        }
        let Some(request) = state.wanted.clone() else {
            continue;
        };
        drop(state);
        // A summary that cannot be loaded now leaves the one shown.
        let summary = ipc::summary(&request.host, &request.path, request.base.as_deref()).ok();
        state = lock.lock().unwrap();
        if state.stopped {
            return;
        }
        if let Some(summary) = summary {
            state.latest = Some(((request.host.id, request.path.clone()), summary));
            drop(state);
            notify();
            state = lock.lock().unwrap();
        }
        state = wake
            .wait_timeout_while(state, REFRESH, |s| {
                s.wanted.as_ref() == Some(&request) && !s.stopped
            })
            .unwrap()
            .0;
    }
}

/// How many rows each section gets out of `rows`, for sections that want
/// `wanted` rows each: an equal share, with what a small section leaves
/// going to the larger ones.
pub fn share(wanted: &[usize], rows: usize) -> Vec<usize> {
    let mut given = vec![0; wanted.len()];
    let mut left = rows;
    let mut open: Vec<usize> = (0..wanted.len()).filter(|&i| wanted[i] > 0).collect();
    while left > 0 && !open.is_empty() {
        let each = (left / open.len()).max(1);
        for &i in &open {
            let add = each.min(wanted[i] - given[i]).min(left);
            given[i] += add;
            left -= add;
        }
        open.retain(|&i| given[i] < wanted[i]);
    }
    given
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_shared_fairly_and_small_sections_give_theirs_away() {
        assert_eq!(share(&[2, 30, 30], 20), [2, 9, 9]);
        assert_eq!(share(&[0, 3, 4], 20), [0, 3, 4]);
        assert_eq!(share(&[10, 10], 5), [3, 2]);
        assert_eq!(share(&[5, 5, 5], 0), [0, 0, 0]);
    }
}
