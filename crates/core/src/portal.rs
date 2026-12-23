//! What a portal and the machine it belongs to tell each other. Portals
//! show the sessions of another host in this machine's tmux; the
//! `agent-mux-portal` crate runs them.

use serde::{Deserialize, Serialize};

/// Marks the local sessions that show another host, with the host's name.
/// They are not workspaces: opening a remote pane makes them again.
pub const PORTAL_OPTION: &str = "@agent-mux-portal";

/// A session of a host's tmux.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSession {
    /// The session's ID, such as `$3`, which stays when it is renamed.
    pub id: String,
    pub name: String,
}

/// What a host asks of the machine whose portal pressed a key there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Request {
    /// Open this machine's list over the portal.
    List,
    /// Open this machine's finder over the portal.
    Find,
    /// Switch to the session shown before the portal.
    Last,
    /// The portal's client moved to another session of the host: show that
    /// one, in its own portal.
    Show { session: RemoteSession },
}

/// A request, with the host's session whose portal it came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub portal: String,
    pub request: Request,
}
