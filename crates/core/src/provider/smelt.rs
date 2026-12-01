//! Smelt reports the state of each of its sessions with `smelt status`.

use std::collections::HashMap;
use std::process::Command;

use serde::Deserialize;

use super::Observed;
use crate::pane::Activity;

/// What each running smelt reports, by its process ID.
pub(super) fn activity() -> HashMap<u32, Observed> {
    let _g = smelt_perf::perf::begin("provider.smelt_status_all");
    let Ok(out) = Command::new("smelt")
        .args(["status", "--all", "--json"])
        .output()
    else {
        return HashMap::new();
    };
    if !out.status.success() {
        return HashMap::new();
    }
    serde_json::from_slice::<Vec<Status>>(&out.stdout)
        .unwrap_or_default()
        .into_iter()
        .map(|status| (status.pid, status.observed()))
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
struct Status {
    pid: u32,
    state: State,
    #[serde(default)]
    session_id: Option<String>,
}

impl Status {
    fn observed(self) -> Observed {
        Observed {
            activity: self.state.activity(),
            completed: matches!(self.state, State::Completed),
            session: self.session_id,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Busy,
    Waiting,
    Completed,
    #[serde(other)]
    Inactive,
}

impl State {
    fn activity(self) -> Activity {
        match self {
            Self::Busy => Activity::Busy,
            Self::Waiting => Activity::Waiting,
            Self::Completed | Self::Inactive => Activity::Inactive,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn activity(state: &str) -> Activity {
        let json = format!(r#"{{"pid":1,"state":"{state}"}}"#);
        serde_json::from_str::<Status>(&json)
            .unwrap()
            .state
            .activity()
    }

    #[test]
    fn busy_and_waiting_are_distinct_activities() {
        assert_eq!(activity("busy"), Activity::Busy);
        assert_eq!(activity("waiting"), Activity::Waiting);
    }

    #[test]
    fn other_provider_states_are_inactive() {
        for state in ["idle", "needs_attention", "completed", "future_state"] {
            assert_eq!(activity(state), Activity::Inactive);
        }
    }
}
