//! What every part of agent-mux shares: the hosts it runs commands on, the
//! panes it shows, the state files, workspaces, the agent providers, and the
//! protocol and lifecycle of the daemon.

pub mod daemon;
pub mod host;
pub mod ipc;
pub mod pane;
pub mod paths;
pub mod portal;
pub mod provider;
pub mod state;
pub mod store;
pub mod tmux;
pub mod workspace;
