//! Smelt reports the state of each of its sessions with `smelt status`.

use std::process::Command;

use serde::Deserialize;

use super::{Observed, Sessions};
use crate::pane::Activity;

/// What each running smelt session reports, by its process ID. Only agent
/// sessions publish a status, so tools such as `smelt diff` are not listed.
/// None when the status cannot be read.
pub(super) fn sessions() -> Option<Sessions> {
    let _g = smelt_perf::perf::begin("provider.smelt_status_all");
    let out = Command::new("smelt")
        .args(["status", "--all", "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let statuses = serde_json::from_slice::<Vec<Status>>(&out.stdout).ok()?;
    Some(
        statuses
            .into_iter()
            .map(|status| (status.pid, status.observed()))
            .collect(),
    )
}

#[derive(Debug, Clone, Deserialize)]
struct Status {
    pid: u32,
    state: State,
    /// Background processes still running, whether or not they resume the agent.
    #[serde(default)]
    running_procs: u32,
    session: Session,
}

/// The session a smelt process shows.
#[derive(Debug, Clone, Deserialize)]
struct Session {
    id: String,
    #[serde(default)]
    slug: Option<String>,
}

impl Status {
    fn observed(self) -> Observed {
        let completed = matches!(self.state, State::Completed);
        Observed {
            activity: self.state.activity(),
            completed,
            leftovers: completed && self.running_procs > 0,
            session: Some(self.session.id),
            slug: self.session.slug,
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
        let json = format!(r#"{{"pid":1,"state":"{state}","session":{{"id":"a"}}}}"#);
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
    fn session_gives_resume_id_and_slug() {
        let json = r#"{"pid":1,"state":"idle","session":{"id":"ab","slug":"fix-login","title":"Fix login"}}"#;
        let observed = serde_json::from_str::<Status>(json).unwrap().observed();
        assert_eq!(observed.session.as_deref(), Some("ab"));
        assert_eq!(observed.slug.as_deref(), Some("fix-login"));
    }

    #[test]
    fn only_a_completed_session_leaves_processes_behind() {
        for (state, procs, leftovers) in [
            ("completed", 1, true),
            ("completed", 0, false),
            ("busy", 1, false),
            ("waiting", 1, false),
        ] {
            let json = format!(
                r#"{{"pid":1,"state":"{state}","running_procs":{procs},"session":{{"id":"a"}}}}"#
            );
            let status = serde_json::from_str::<Status>(&json).unwrap();
            assert_eq!(status.observed().leftovers, leftovers, "{state} {procs}");
        }
    }

    #[test]
    fn other_provider_states_are_inactive() {
        for state in ["idle", "needs_attention", "completed", "future_state"] {
            assert_eq!(activity(state), Activity::Inactive);
        }
    }
}
