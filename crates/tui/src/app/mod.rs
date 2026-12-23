//! The sidebar's state: every host's panes, projects and workspaces, the
//! rows they make, the selection, and what waits to be sent.

mod commands;
mod config_error;
mod edits;
mod items;
mod model;
mod preview;
mod reorder;
mod requests;
mod runtime;
mod search;
mod selection;
mod sidebar;
#[cfg(test)]
mod tests;
mod undo;
mod visual;

pub use runtime::run;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use smelt_term::geometry::Rect;
use smelt_term::grid::{Color, Style};
use smelt_term::line::Line;
use smelt_term::{
    Axis, Constraint, DividerStyles, HitRegistry, LayoutTree, NoopSizer, PaintId, ResolvedLayout,
    Split, SplitOptions, SplitResizeMode, SplitResponse, SplitSize, Surface,
};

use agent_mux_config::View;
use agent_mux_core::host::{Host, HostId};
use agent_mux_core::ipc::{LinkState, Places};
use agent_mux_core::pane::{Pane, PaneId, PaneKey};
use agent_mux_core::state::{
    CachedProject, CachedSession, HostCache, Snapshot, UiPaneState, UiState, load_snapshot,
    load_ui_state,
};
use agent_mux_core::workspace::Workspace;

use self::edits::Edits;
use self::model::{
    Capture, CheckoutKey, Hit, PlaceKey, Section, TreeItem, WorkspaceKey, nearest_pane, selectable,
};
use self::requests::Request;
use crate::actions::{self, Action};
use crate::cache::{CachedPreview, ViewState};
use crate::capture::Frame;
use crate::keymap::{Keymap, Stroke};
use crate::summary::Summary;

/// The panes of the screen: the list, the preview beside it, and in a
/// portal session the host's status line under them.
const SIDEBAR: PaintId = PaintId(1);
const PREVIEW: PaintId = PaintId(3);
const STATUS_LINE: PaintId = PaintId(4);
/// The narrowest the list and the preview get.
const MIN_SIDEBAR: u16 = 20;
const MIN_PREVIEW: u16 = 20;
/// How long the list waits for a first state before it says it is loading.
const LOADING_DELAY: Duration = Duration::from_millis(200);
/// How long the first frame waits for the live preview of the selected
/// pane, so it does not show the saved one and replace it a moment later.
/// A local capture takes about 20ms; a slower one shows the saved preview.
const FIRST_PREVIEW_WAIT: Duration = Duration::from_millis(80);

/// What the loop does after an event.
#[derive(Debug)]
enum Effect {
    None,
    Redraw,
    Quit,
}

/// What waits for the user to confirm it.
enum Confirmation {
    /// An action in one checkout.
    Action(Box<Action>, actions::Target),
    /// Killing several agents.
    Kill(Vec<PaneKey>),
    /// Deleting linked worktrees, with their agents, and forgetting the
    /// projects of main checkouts.
    Remove {
        worktrees: Vec<actions::Target>,
        projects: Vec<CheckoutKey>,
    },
}

/// An action that runs in a checkout.
struct Running {
    checkout: CheckoutKey,
    /// The checkout's section when the action started; it stays there.
    section: Option<Section>,
    description: String,
}

/// What the list knows of one host.
struct HostState {
    host: Host,
    /// The color of the host's name; none for this machine.
    color: Option<Color>,
    /// What the host's daemon published last, and the marks it keeps for its
    /// panes and projects.
    snapshot: Snapshot,
    ui_state: UiState,
    /// The changes made here that they do not have yet.
    edits: Edits,
    /// The marks of its panes with those changes, as the list shows them.
    marks: HashMap<PaneId, UiPaneState>,
    /// Why the host's daemon cannot be reached, while it cannot.
    err: Option<String>,
    /// Whether this machine's daemon has a link to the host now.
    up: bool,
}

impl HostState {
    fn new(host: Host, color: Option<Color>) -> Self {
        Self {
            host,
            color,
            snapshot: Snapshot::default(),
            ui_state: UiState::default(),
            edits: Edits::default(),
            marks: HashMap::new(),
            err: None,
            up: false,
        }
    }

    /// Takes the marks the host keeps, unless they are older than the ones
    /// here. Returns whether they are newer.
    fn take_marks(&mut self, ui_state: UiState) -> bool {
        let newer = ui_state.updated_at > self.ui_state.updated_at;
        if ui_state.updated_at >= self.ui_state.updated_at {
            self.ui_state = ui_state;
        }
        newer
    }
}

/// The finder: one query over agents, checkouts, workspaces and the
/// directories of every host.
struct Finder {
    query: String,
    search: search::Search,
    /// What Esc goes back to.
    back: FinderBack,
    /// Keys act on the selected row, as in the list, instead of typing.
    keys: bool,
}

/// What closing the finder goes back to.
enum FinderBack {
    /// The list, at the row the finder opened on.
    List(Option<TreeItem>),
    /// Nothing: agent-mux opened in the finder, so closing it quits.
    Quit,
}

struct App {
    /// This machine first, then the configured hosts, by `HostId`.
    hosts: Vec<HostState>,
    panes: HashMap<PaneKey, Pane>,
    items: Vec<TreeItem>,
    cursor: usize,
    view: View,
    /// The selection of the hidden view, restored when it returns.
    hidden_selection: Option<TreeItem>,
    /// A row to select once it appears, until the user moves the cursor.
    wanted: Option<TreeItem>,
    confirmation: Option<Confirmation>,
    /// The row a visual range began on; the range runs from it to the cursor.
    visual: Option<TreeItem>,
    /// Actions that run in the background and keep the list open.
    running: Vec<Running>,
    /// The last captured preview of each agent, shown until a fresh one arrives.
    previews: HashMap<PaneKey, Capture>,
    /// The selected pane without a capture yet, and since when. A capture
    /// that arrives soon replaces nothing, so no placeholder flashes.
    preview_missing: Option<(PaneKey, Instant)>,
    /// The Git summary of each checkout selected so far, by host and path,
    /// shown until a fresh one arrives.
    summaries: HashMap<(HostId, String), Summary>,
    /// The widest agent label of each project, to align its rows.
    project_win_width: HashMap<(HostId, String), usize>,
    width: u16,
    height: u16,
    sidebar: Split,
    /// The host's status line in a portal session, which has none of its own.
    status_line: Option<Line<'static>>,
    show_help: bool,
    /// Keys pressed so far toward a longer binding.
    pending: Vec<Stroke>,
    expanded_section: Option<Section>,
    /// The first row the list shows, which scrolls only to keep the cursor
    /// in view, as Vim's window does.
    top: usize,
    keymap: Keymap,
    /// The projects of all hosts that stay listed or run something.
    projects: Vec<CachedProject>,
    /// The dormant workspaces of all hosts.
    dormant: Vec<(HostId, Workspace)>,
    /// The workspace being restored, to open once it runs.
    restoring: Option<WorkspaceKey>,
    /// The live sessions of all hosts.
    sessions: Vec<(HostId, CachedSession)>,
    /// The directories each host offers to open.
    places: HashMap<HostId, std::sync::Arc<Places>>,
    search_tx: Option<std::sync::mpsc::Sender<runtime::Msg>>,
    /// The finder, while it is open.
    finder: Option<Finder>,
    /// The directory whose workspace is opening, to show once it runs.
    opening: Option<PlaceKey>,
    count: usize,
    err: Option<String>,
    daemon_err: Option<String>,
    loading_since: Option<Instant>,
    /// This machine's selection and sidebar width.
    view_state: ViewState,
    /// Mark changes to undo, the last one last, and undone ones to redo.
    done: Vec<undo::Marks>,
    undone: Vec<undo::Marks>,
    /// What the loop is to run outside the list.
    requests: Vec<Request>,
    hits: HitRegistry<Hit>,
}

fn sidebar_split(width: u16) -> Split {
    Split::new(
        Axis::Horizontal,
        SplitOptions {
            size: SplitSize::Cells(width),
            minimum: [MIN_SIDEBAR, MIN_PREVIEW],
            resize_mode: SplitResizeMode::Cells,
            styles: Some(DividerStyles {
                normal: Style::new().fg(Color::DarkGrey),
                active: Style::new().fg(Color::Grey),
            }),
        },
    )
}

impl App {
    fn new(hosts: Vec<HostState>, keymap: Keymap, view_state: ViewState) -> Self {
        Self {
            hosts,
            panes: HashMap::new(),
            items: Vec::new(),
            cursor: 0,
            view: View::Agents,
            hidden_selection: None,
            wanted: None,
            confirmation: None,
            visual: None,
            running: Vec::new(),
            previews: HashMap::new(),
            preview_missing: None,
            summaries: HashMap::new(),
            project_win_width: HashMap::new(),
            width: 0,
            height: 0,
            sidebar: sidebar_split(view_state.sidebar_width),
            status_line: None,
            show_help: false,
            pending: Vec::new(),
            expanded_section: None,
            top: 0,
            keymap,
            projects: Vec::new(),
            dormant: Vec::new(),
            restoring: None,
            sessions: Vec::new(),
            places: HashMap::new(),
            search_tx: None,
            finder: None,
            opening: None,
            count: 0,
            err: None,
            daemon_err: None,
            loading_since: None,
            view_state,
            done: Vec::new(),
            undone: Vec::new(),
            requests: Vec::new(),
            hits: HitRegistry::new(),
        }
    }

    /// Shows every host as this machine last saw it, until its daemon
    /// answers, and selects the row to start on.
    fn restore(&mut self) {
        self.loading_since = Some(Instant::now());
        if let Some(snapshot) = load_snapshot() {
            self.apply_snapshot(HostId::LOCAL, snapshot, load_ui_state());
        }
        self.apply_host_caches();
        // Chosen from every host's saved list, not from the first one loaded.
        self.focus_startup_session();
        self.load_previews();
    }

    /// Shows each pane as it was last captured, until a new capture arrives.
    fn load_previews(&mut self) {
        for cached in CachedPreview::load_all() {
            let Some(host) = self.host_named(&cached.host) else {
                continue;
            };
            let Some(id) = PaneId::parse(&cached.pane) else {
                continue;
            };
            let key = PaneKey { host, id };
            if self.panes.contains_key(&key) {
                self.previews.insert(key, Capture::new(cached.content));
            }
        }
    }

    fn save_previews(&self) {
        let previews: Vec<CachedPreview> = self
            .previews
            .iter()
            .map(|(key, capture)| CachedPreview {
                host: if key.host == HostId::LOCAL {
                    String::new()
                } else {
                    self.host(key.host).host.name.clone()
                },
                pane: key.id.as_str().to_string(),
                content: capture.text.clone(),
            })
            .collect();
        let _ = CachedPreview::save_all(&previews);
    }

    /// Shows each other host as this machine's daemon last saw it, until
    /// the daemon answers.
    fn apply_host_caches(&mut self) {
        let remote: Vec<(HostId, String)> = self
            .hosts
            .iter()
            .filter(|state| !state.host.is_local())
            .map(|state| (state.host.id, state.host.name.clone()))
            .collect();
        for (host, name) in remote {
            if let Some(cache) = HostCache::load(&name) {
                self.apply_host_cache(host, cache);
            }
        }
    }

    fn apply_host_cache(&mut self, host: HostId, cache: HostCache) {
        self.apply_snapshot(host, cache.snapshot, cache.ui_state);
        // A restarted daemon counts its revisions from the start again, and
        // its first state must still replace this one.
        let snapshot = &mut self.host_mut(host).snapshot;
        snapshot.revision = 0;
        snapshot.generation = 0;
    }

    fn host(&self, host: HostId) -> &HostState {
        &self.hosts[host.index()]
    }

    fn host_mut(&mut self, host: HostId) -> &mut HostState {
        &mut self.hosts[host.index()]
    }

    /// Saved host names refer to SSH hosts. An empty name means this machine.
    fn host_named(&self, name: &str) -> Option<HostId> {
        if name.is_empty() {
            return Some(HostId::LOCAL);
        }
        self.hosts
            .iter()
            .find(|state| !state.host.is_local() && state.host.name == name)
            .map(|state| state.host.id)
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        if self.sidebar.preferred_size() == SplitSize::Cells(0) {
            self.sidebar
                .set_preferred_size(SplitSize::Cells((width / 4).max(MIN_SIDEBAR)));
        }
    }

    /// Shows `text` as the host's status line. Returns whether it changed.
    fn set_status_line(&mut self, text: &str) -> bool {
        let line = Some(model::preview_lines(text).pop().unwrap_or_default());
        let changed = self.status_line != line;
        self.status_line = line;
        changed
    }

    fn layout(&self) -> LayoutTree {
        let panes = LayoutTree::split(
            self.sidebar.clone(),
            LayoutTree::leaf(SIDEBAR),
            LayoutTree::leaf(PREVIEW),
        );
        if self.status_line.is_none() {
            return panes;
        }
        LayoutTree::vbox(vec![
            (Constraint::Fill, panes),
            (Constraint::Length(1), LayoutTree::leaf(STATUS_LINE)),
        ])
    }

    fn resolved_layout(&self) -> ResolvedLayout {
        self.layout()
            .resolve(Rect::new(0, 0, self.width, self.height), &NoopSizer)
    }

    fn sidebar_width(&self) -> u16 {
        let layout = self.resolved_layout();
        let available = layout
            .split(self.sidebar.id())
            .map_or(0, |split| split.geometry.available);
        self.sidebar.preferred_size().resolve(available)
    }

    fn apply_split_response(&mut self, response: &SplitResponse) {
        if response.ended() && response.changed {
            self.save_view();
        }
    }

    /// Ends a divider drag in progress. Returns whether one was active.
    fn cancel_resize(&mut self, surface: &mut Surface) -> bool {
        let Some(response) = surface.cancel_split_drag() else {
            return false;
        };
        if response.changed {
            self.save_view();
        }
        true
    }

    /// Takes in how this machine's daemon reaches `host`. Returns whether
    /// the list changed.
    fn set_link(&mut self, host: HostId, link: LinkState) -> bool {
        let up = link == LinkState::Up;
        let err = match link {
            LinkState::Down { error } => Some(error),
            LinkState::Connecting | LinkState::Up => None,
        };
        let state = self.host_mut(host);
        // A daemon that just answered can list its directories.
        let came_up = up && !state.up;
        state.up = up;
        let changed = state.err != err;
        state.err = err;
        if came_up {
            let host = state.host.clone();
            self.requests.push(Request::Places(host));
        }
        changed
    }

    /// Takes in a new frame of the pane `key`. A frame that tells why there
    /// is no new screen keeps the last one, and shows only while there is
    /// none. Returns, when the preview changed, whether it is the pane's
    /// first.
    fn apply_frame(&mut self, key: PaneKey, frame: Frame) -> Option<bool> {
        if !self.panes.contains_key(&key) {
            return None;
        }
        let first = !self.previews.contains_key(&key);
        let text = match frame {
            Ok(content) => content,
            Err(_) if !first => return None,
            Err(error) => format!("preview {error}"),
        };
        if self
            .previews
            .get(&key)
            .is_some_and(|capture| capture.text == text)
        {
            return None;
        }
        self.previews.insert(key, Capture::new(text));
        Some(first)
    }

    /// Takes in a snapshot of `host`, with the marks its daemon keeps.
    /// Returns whether the list changed.
    fn apply_snapshot(&mut self, host: HostId, snapshot: Snapshot, ui_state: UiState) -> bool {
        let state = self.host_mut(host);
        if snapshot.revision < state.snapshot.revision {
            return false;
        }
        let marked = state.take_marks(ui_state);
        let listed = snapshot.generation != state.snapshot.generation;
        let settled = state.edits.settle(snapshot.revision);
        state.snapshot = snapshot;
        if !listed && !marked && !settled {
            return false;
        }
        self.show_host(host);
        true
    }

    /// Takes the panes, projects, sessions and workspaces of `host` from
    /// what it published last, with the changes it does not have yet.
    fn reload_host(&mut self, host: HostId) {
        let state = self.host(host);
        let mut snapshot = state.snapshot.clone();
        let mut ui_state = state.ui_state.clone();
        state.edits.show(&mut snapshot, &mut ui_state);
        for pane in &mut snapshot.panes {
            pane.host = host;
            if let Some(marks) = ui_state.panes.get(&pane.pane_id) {
                marks.show(pane);
            }
        }
        for project in &mut snapshot.projects {
            project.host = host;
        }
        snapshot.projects.retain(|project| {
            ui_state.projects.contains(&project.root)
                || snapshot
                    .panes
                    .iter()
                    .any(|pane| pane.project_root == project.root)
                || snapshot
                    .sessions
                    .iter()
                    .any(|session| session.project_root == project.root)
        });
        self.host_mut(host).marks = ui_state.panes;

        self.panes.retain(|key, _| key.host != host);
        self.panes
            .extend(snapshot.panes.into_iter().map(|pane| (pane.key(), pane)));
        self.projects.retain(|project| project.host != host);
        self.projects.extend(snapshot.projects);
        self.sessions.retain(|(owner, _)| *owner != host);
        self.sessions
            .extend(snapshot.sessions.into_iter().map(|session| (host, session)));
        self.dormant.retain(|(owner, _)| *owner != host);
        self.dormant.extend(
            snapshot
                .dormant
                .into_iter()
                .map(|workspace| (host, workspace)),
        );
        self.dormant
            .sort_by(|(a, x), (b, y)| a.cmp(b).then(x.name.cmp(&y.name)));
    }

    /// Reloads `host` and rebuilds the rows, keeping the selection.
    fn show_host(&mut self, host: HostId) {
        let selected_item = self.items.get(self.cursor).cloned();
        self.reload_host(host);
        self.previews.retain(|key, _| self.panes.contains_key(key));
        let projects = &self.projects;
        self.summaries.retain(|(host, path), _| {
            projects.iter().any(|project| {
                project.host == *host && project.worktrees.iter().any(|tree| &tree.path == path)
            })
        });
        if self.finder.is_some() {
            self.refresh_items();
            return;
        }
        let wanted = self.wanted.take();
        if let Some(item) = wanted.clone().filter(|item| self.item_exists(item)) {
            self.select_item(item);
        } else {
            self.follow_into_section(selected_item.as_ref());
            if !selected_item.as_ref().is_some_and(selectable) {
                self.focus_startup_session();
            } else {
                self.rebuild_items();
                self.restore_selection(selected_item.as_ref());
                self.collapse_unfocused_section();
                if self.current_pane().is_none()
                    && self.current_worktree().is_none()
                    && !matches!(
                        self.items.get(self.cursor),
                        Some(TreeItem::Dormant(_) | TreeItem::SectionHeader(_, _))
                    )
                {
                    self.focus_first_session();
                }
            }
            self.wanted = wanted;
        }
    }

    fn find_pane(&self, key: &PaneKey) -> Option<usize> {
        self.items
            .iter()
            .position(|it| matches!(it, TreeItem::Pane(other) if other == key))
    }

    /// Rebuilds the rows after the selected ones went away, and selects the
    /// row nearest to them.
    fn leave_removed_rows(&mut self) {
        self.rebuild_items();
        self.select_cursor(nearest_pane(&self.items, self.cursor), false);
    }

    /// This machine's selection and sidebar width now.
    fn current_view_state(&self) -> ViewState {
        let mut state = self.view_state.clone();
        match self.view {
            View::Agents => {
                state.pane = self
                    .current_pane()
                    .map(|pane| self.selection(pane.host, pane.pane_id.to_string()));
            }
            View::Projects => {
                state.worktree = self
                    .current_checkout()
                    .map(|checkout| self.selection(checkout.host, checkout.path));
            }
        }
        match &self.hidden_selection {
            Some(TreeItem::Pane(key)) if self.view == View::Projects => {
                state.pane = Some(self.selection(key.host, key.id.to_string()));
            }
            Some(TreeItem::Worktree(checkout)) if self.view == View::Agents => {
                state.worktree = Some(self.selection(checkout.host, checkout.path.clone()));
            }
            _ => {}
        }
        state.sidebar_width = self.sidebar_width();
        state
    }

    /// Stores this machine's selection and sidebar width when they changed.
    fn save_view(&mut self) {
        let view_state = self.current_view_state();
        if view_state != self.view_state {
            self.view_state = view_state;
            self.requests
                .push(Request::SaveView(self.view_state.clone()));
        }
    }
}
