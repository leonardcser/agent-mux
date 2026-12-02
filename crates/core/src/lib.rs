//! What every part of agent-mux shares: the hosts it runs commands on, the
//! panes it shows, the state files, workspaces, the agent providers, the
//! protocol and lifecycle of the daemon, and the link between daemons.

pub mod daemon;
pub mod drops;
pub mod host;
pub mod ipc;
pub mod mux;
pub mod pane;
pub mod paths;
pub mod portal;
pub mod preview;
pub mod provider;
pub mod relay;
pub mod state;
pub mod store;
pub mod summary;
pub mod tmux;
pub mod workspace;
