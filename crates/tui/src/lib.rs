//! The sidebar: the agents and projects of every host, with a live preview
//! of the selected one.

mod actions;
mod app;
mod cache;
mod capture;
mod finder;
mod keymap;
mod status_line;
mod summary;

pub use app::run;
