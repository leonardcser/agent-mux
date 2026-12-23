//! The sidebar's state: every host's panes, projects and workspaces, the
//! rows they make, the selection, and what waits to be sent.

mod commands;
mod config_error;
mod items;
mod model;
mod preview;
mod reorder;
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

use anyhow::Result;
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
    CachedProject, CachedSession, HostCache, PaneMarks, ReadMark, Snapshot, UiState, UiUpdate,
    apply_ui_state, load_snapshot, load_ui_state, panes_from_snapshot,
};
use agent_mux_core::workspace::{Change as WorkspaceChange, Workspace};

use self::model::{
    Capture, CheckoutKey, Hit, PlaceKey, Section, TreeItem, WorkspaceKey, nearest_pane,
    pane_section, selectable,
};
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

/// What the list knows of one host besides its panes and projects.
struct HostState {
    host: Host,
    /// The color of the host's name; none for this machine.
    color: Option<Color>,
    /// The marks the host keeps for its panes and projects.
    ui_state: UiState,
    snapshot_revision: u64,
    snapshot_generation: u64,
    /// Why the host's daemon cannot be reached, while it cannot.
    err: Option<String>,
    /// Whether this machine's daemon has a link to the host now.
    up: bool,
    /// Marks sent to the host and not confirmed yet. Until then, the host's
    /// own copy of its marks is older than this list's.
    saving: usize,
    /// Moves of agents that tmux has yet to make, and the last snapshot that
    /// came meanwhile.
    moving: usize,
    held: Option<(Snapshot, UiState)>,
}

impl HostState {
    fn new(host: Host, color: Option<Color>) -> Self {
        Self {
            host,
            color,
            ui_state: UiState::default(),
            snapshot_revision: 0,
            snapshot_generation: 0,
            err: None,
            up: false,
            saving: 0,
            moving: 0,
            held: None,
        }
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
    preview_gen: u64,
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
    /// The projects of all hosts.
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
    /// Whether to ask the hosts for their directories again: when the
    /// finder opens, and when a host's daemon starts to answer.
    places_wanted: bool,
    /// The finder, while it is open.
    finder: Option<Finder>,
    /// The directory whose workspace is opening, to show once it runs.
    opening: Option<PlaceKey>,
    /// Whether `opening` waits for the loop to send it.
    open_queued: bool,
    /// Main checkouts of projects to forget, until their host confirms.
    pending_forgotten: Vec<CheckoutKey>,
    count: usize,
    err: Option<String>,
    daemon_err: Option<String>,
    loading_since: Option<Instant>,
    /// This machine's selection and sidebar width.
    view_state: ViewState,
    pending_unread_changes: HashMap<PaneKey, bool>,
    /// Mark changes to undo, the last one last, and undone ones to redo.
    done: Vec<undo::Change>,
    undone: Vec<undo::Change>,
    pending_kills: HashMap<PaneKey, Pane>,
    /// Makes moves of agents in tmux, while the loop runs.
    mover: Option<reorder::Mover>,
    /// Marks to send to other hosts, which the loop sends.
    outbox: Vec<(HostId, UiUpdate)>,
    /// Whether `view_state` changed since it was last stored.
    view_unsaved: bool,
    /// Workspace changes to send to their hosts, which the loop sends.
    workspace_changes: Vec<(WorkspaceKey, WorkspaceChange)>,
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
            preview_gen: 1,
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
            places_wanted: false,
            finder: None,
            opening: None,
            open_queued: false,
            pending_forgotten: Vec::new(),
            count: 0,
            err: None,
            daemon_err: None,
            loading_since: None,
            view_state,
            pending_unread_changes: HashMap::new(),
            done: Vec::new(),
            undone: Vec::new(),
            pending_kills: HashMap::new(),
            mover: None,
            outbox: Vec::new(),
            view_unsaved: false,
            workspace_changes: Vec::new(),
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
        let state = self.host_mut(host);
        state.snapshot_revision = 0;
        state.snapshot_generation = 0;
    }

    fn host(&self, host: HostId) -> &HostState {
        &self.hosts[usize::from(host.0)]
    }

    fn host_mut(&mut self, host: HostId) -> &mut HostState {
        &mut self.hosts[usize::from(host.0)]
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
            self.save_state();
        }
    }

    /// Ends a divider drag in progress. Returns whether one was active.
    fn cancel_resize(&mut self, surface: &mut Surface) -> bool {
        let Some(response) = surface.cancel_split_drag() else {
            return false;
        };
        if response.changed {
            self.save_state();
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
        self.places_wanted |= came_up;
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
    fn apply_snapshot(&mut self, host: HostId, snapshot: Snapshot, ui_state: UiState) -> bool {
        let state = self.host_mut(host);
        if snapshot.revision < state.snapshot_revision {
            return false;
        }
        if state.moving > 0 {
            state.held = Some((snapshot, ui_state));
            return false;
        }
        state.snapshot_revision = snapshot.revision;
        // Marks sent and not confirmed yet are newer than the host's copy.
        let ui_is_older = state.saving > 0 || ui_state.is_older_than(&state.ui_state);
        let ui_changed = !ui_is_older && ui_state.updated_at != state.ui_state.updated_at;
        if !ui_is_older {
            state.ui_state = ui_state;
        }
        if snapshot.generation == state.snapshot_generation && !ui_changed {
            return false;
        }
        state.snapshot_generation = snapshot.generation;
        let mut projects = snapshot.projects.clone();
        for project in &mut projects {
            project.host = host;
        }
        let mut panes = panes_from_snapshot(&snapshot);
        for pane in &mut panes {
            pane.host = host;
        }
        apply_ui_state(&mut panes, &self.host(host).ui_state);
        self.hide_pending_kills(host, &mut panes);
        self.projects.retain(|project| project.host != host);
        self.projects.extend(projects);
        self.sessions.retain(|(owner, _)| *owner != host);
        self.sessions.extend(
            snapshot
                .sessions
                .iter()
                .cloned()
                .map(|session| (host, session)),
        );
        self.dormant.retain(|(owner, _)| *owner != host);
        self.dormant.extend(
            snapshot
                .dormant
                .into_iter()
                .map(|workspace| (host, workspace)),
        );
        self.dormant
            .sort_by(|(a, x), (b, y)| a.cmp(b).then(x.name.cmp(&y.name)));
        self.replace_panes(host, panes);
        true
    }

    /// Replaces the panes of `host`.
    fn replace_panes(&mut self, host: HostId, panes: Vec<Pane>) {
        let selected_item = self.items.get(self.cursor).cloned();
        self.panes.retain(|key, _| key.host != host);
        self.panes.extend(panes.into_iter().map(|p| (p.key(), p)));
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
        if self.current_pane().is_none() {
            self.preview_gen += 1;
        }
    }

    fn find_pane(&self, key: &PaneKey) -> Option<usize> {
        self.items
            .iter()
            .position(|it| matches!(it, TreeItem::Pane(other) if other == key))
    }

    /// Hides the agents being killed, and selects the row nearest to them.
    fn remove_panes(&mut self, keys: &[PaneKey]) {
        for key in keys {
            let Some(pane) = self.panes.remove(key) else {
                continue;
            };
            self.pending_unread_changes.remove(key);
            self.pending_kills.insert(key.clone(), pane);
        }
        self.rebuild_items();
        self.select_cursor(nearest_pane(&self.items, self.cursor), false);
        self.preview_gen += 1;
    }

    fn restore_pending_kill(&mut self, key: &PaneKey) {
        let Some(pane) = self.pending_kills.remove(key) else {
            return;
        };
        self.expanded_section = pane_section(&pane);
        self.panes.insert(key.clone(), pane);
        self.rebuild_items();
        self.cursor = self
            .find_pane(key)
            .unwrap_or_else(|| nearest_pane(&self.items, self.cursor));
        self.preview_gen += 1;
    }

    /// Drops the panes of `host` that are being killed, and forgets kills
    /// whose pane is gone.
    fn hide_pending_kills(&mut self, host: HostId, panes: &mut Vec<Pane>) {
        let alive: std::collections::HashSet<PaneKey> = panes.iter().map(Pane::key).collect();
        self.pending_kills
            .retain(|key, _| key.host != host || alive.contains(key));
        panes.retain(|pane| !self.pending_kills.contains_key(&pane.key()));
    }

    /// The marks of `host`'s panes and projects that changed since its
    /// marks were last saved.
    fn ui_update(&self, host: HostId) -> UiUpdate {
        let saved = &self.host(host).ui_state;
        let mut update = UiUpdate::default();
        for p in self.panes.values().filter(|p| p.host == host) {
            let current = saved.panes.get(p.pane_id.as_str());
            let read = self.pending_unread_changes.get(&p.key()).map(|unread| {
                if *unread {
                    ReadMark::Unread
                } else {
                    ReadMark::Read(p.park_epoch)
                }
            });
            let unchanged = current.is_some_and(|ui| ui.stashed) == p.stashed
                && current.and_then(|ui| ui.parked_since) == p.parked_since;
            if unchanged && read.is_none() {
                continue;
            }
            update.panes.insert(
                p.pane_id.to_string(),
                PaneMarks {
                    stashed: p.stashed,
                    parked_since: p.parked_since,
                    read,
                },
            );
        }
        update.forgotten = self
            .pending_forgotten
            .iter()
            .filter(|main| main.host == host)
            .map(|main| main.root.clone())
            .collect();
        update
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

    /// Queues this machine's view, and the marks that changed on each host,
    /// for [`send_saves`]. Until a host confirms, the list shows the marks as
    /// sent.
    fn save_state(&mut self) {
        for host in 0..self.hosts.len() {
            let host = HostId(host as u16);
            let update = self.ui_update(host);
            if update.is_empty() {
                continue;
            }
            let state = self.host_mut(host);
            update.apply(&mut state.ui_state);
            state.saving += 1;
            self.outbox.push((host, update));
        }
        self.pending_unread_changes.clear();
        self.pending_forgotten.clear();
        let view_state = self.current_view_state();
        self.view_unsaved |= view_state != self.view_state;
        self.view_state = view_state;
    }

    /// Takes a host's answer to marks sent to it. Returns whether the list
    /// changed.
    fn finish_save(&mut self, host: HostId, result: Result<UiState, String>) -> bool {
        let state = self.host_mut(host);
        state.saving = state.saving.saturating_sub(1);
        match result {
            Ok(ui_state) => {
                if state.saving == 0 {
                    state.ui_state = ui_state;
                }
                false
            }
            Err(err) => {
                // The host's next snapshot shows its marks again.
                state.snapshot_generation = 0;
                self.err = Some(format!("{}: {err}", self.host(host).host.name));
                true
            }
        }
    }
}
