//! Smelt reports the state of each of its sessions with `smelt status`.

use std::process::Command;

use serde::Deserialize;

use super::{Observed, Sessions};
use crate::pane::Activity;

/// What each running smelt session reports, by the ID of its process and of
/// each process that shows it. Only agent sessions publish a status, so tools such as `smelt diff` are not listed.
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
    Some(by_process(statuses))
}

fn by_process(statuses: Vec<Status>) -> Sessions {
    let mut sessions = Sessions::new();
    for status in statuses {
        let processes: Vec<u32> = std::iter::once(status.pid)
            .chain(status.window)
            .chain(status.windows.iter().copied())
            .collect();
        let observed = status.observed();
        sessions.extend(processes.into_iter().map(|pid| (pid, observed.clone())));
    }
    sessions
}

#[derive(Debug, Clone, Deserialize)]
struct Status {
    pid: u32,
    /// The process whose terminal shows the session, when the session runs in
    /// a process of its own. Smelt names either one window or all of them.
    #[serde(default)]
    window: Option<u32>,
    #[serde(default)]
    windows: Vec<u32>,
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
        Observed {
            activity: self.state.activity(),
            completed: matches!(self.state, State::Completed),
            background: self.running_procs > 0,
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
    fn a_session_is_found_by_its_process_and_by_each_window_that_shows_it() {
        let json = r#"[
            {"pid":1,"window":null,"state":"idle","session":{"id":"own"}},
            {"pid":2,"window":20,"state":"busy","session":{"id":"one"}},
            {"pid":3,"windows":[30,31],"state":"busy","session":{"id":"many"}}
        ]"#;
        let sessions = by_process(serde_json::from_str(json).unwrap());
        let mut found: Vec<(u32, &str)> = sessions
            .iter()
            .map(|(pid, observed)| (*pid, observed.session.as_deref().unwrap()))
            .collect();
        found.sort_unstable();
        assert_eq!(
            found,
            [
                (1, "own"),
                (2, "one"),
                (3, "many"),
                (20, "one"),
                (30, "many"),
                (31, "many")
            ]
        );
    }

    #[test]
    fn other_provider_states_are_inactive() {
        for state in ["idle", "needs_attention", "completed", "future_state"] {
            assert_eq!(activity(state), Activity::Inactive);
        }
    }
}
