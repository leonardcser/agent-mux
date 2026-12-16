//! The rows of the lists and the keys that name them across hosts, and
//! the helpers that walk a list of rows.

use smelt_term::Line;
use smelt_term::ansi::parse_ansi_lines;

use agent_mux_config::View;
use agent_mux_core::host::HostId;
use agent_mux_core::pane::{Pane, PaneKey};
use agent_mux_core::state::CachedProject;

use crate::actions::{self};

#[derive(Clone, Debug)]
pub(super) enum Hit {
    Pane(PaneKey),
    /// An agent's row in a checkout's preview.
    Agent(PaneKey),
    Worktree(CheckoutKey),
    Dormant(WorkspaceKey),
    Place(PlaceKey),
    Section(Section),
    View(View),
}

/// A directory on a host, which the finder offers to open.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct PlaceKey {
    pub(super) host: HostId,
    pub(super) path: String,
}

/// A workspace on a host, by its session name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct WorkspaceKey {
    pub(super) host: HostId,
    pub(super) name: String,
}

/// A checkout on a host: its project's root and its own path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct CheckoutKey {
    pub(super) host: HostId,
    pub(super) root: String,
    pub(super) path: String,
}

impl CheckoutKey {
    pub(super) fn new(host: HostId, root: &str, path: &str) -> Self {
        Self {
            host,
            root: root.to_string(),
            path: path.to_string(),
        }
    }

    /// The main checkout of the same project.
    pub(super) fn main(&self) -> Self {
        Self::new(self.host, &self.root, &self.root)
    }

    pub(super) fn is_main(&self) -> bool {
        self.path == self.root
    }

    /// Whether `pane` runs in this checkout.
    pub(super) fn contains(&self, pane: &Pane) -> bool {
        pane.host == self.host && pane.project_root == self.root && pane.checkout == self.path
    }

    pub(super) fn of_project(&self, project: &CachedProject) -> bool {
        project.host == self.host && project.root == self.root
    }
}

/// A collapsible section of rows, shared by all hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Section {
    pub(super) kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// Agents parked until they need you.
    Parked,
    Stashed,
    /// Checkouts without agents.
    Idle,
    /// Workspaces whose tmux server went away.
    Dormant,
}

impl Section {
    pub(super) const fn new(kind: Kind) -> Self {
        Self { kind }
    }

    pub(super) fn title(self) -> &'static str {
        match self.kind {
            Kind::Parked => "parked",
            Kind::Stashed => "stashed",
            Kind::Idle => "idle",
            Kind::Dormant => "dormant",
        }
    }

    pub(super) fn is(section: Option<Self>, kind: Kind) -> bool {
        section.is_some_and(|section| section.kind == kind)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TreeItem {
    SectionSpacer,
    SectionHeader(Section, usize),
    /// Header of agents whose project is not resolved yet, by its first pane.
    Workspace(PaneKey),
    /// A non-selectable header of a project's agents in a section, by its
    /// main checkout, whose state it shows.
    ProjectGroup(Option<Section>, CheckoutKey),
    Pane(PaneKey),
    /// A non-selectable header of a project's linked worktrees in a section
    /// without its main checkout, by the main checkout.
    ProjectHeader(CheckoutKey),
    Worktree(CheckoutKey),
    /// A workspace to restore, in both views.
    Dormant(WorkspaceKey),
    /// A directory without a checkout row, in the finder.
    Place(PlaceKey),
    /// A non-selectable line above the finder's agents, below its places.
    AgentsDivider,
}

/// A pane's last capture, as tmux sent it and as the preview draws it.
#[derive(Debug, PartialEq)]
pub(super) struct Capture {
    pub(super) text: String,
    pub(super) lines: Vec<Line<'static>>,
}

impl Capture {
    pub(super) fn new(text: String) -> Self {
        let lines = preview_lines(&text);
        Self { text, lines }
    }
}

/// Parses a captured pane: its scrollback, then every row of its screen,
/// blank ones too, so the preview shows the screen as the pane does.
pub(super) fn preview_lines(content: &str) -> Vec<Line<'static>> {
    parse_ansi_lines(content.trim_end_matches('\n'))
}

/// The checkout an action targets.
pub(super) fn target_checkout(target: &actions::Target) -> CheckoutKey {
    CheckoutKey::new(target.host.id, &target.root, &target.path)
}

pub(super) fn pane_section(pane: &Pane) -> Option<Section> {
    if pane.stashed {
        Some(Section::new(Kind::Stashed))
    } else if pane.status.is_working() && pane.parked_since.is_some() {
        Some(Section::new(Kind::Parked))
    } else {
        None
    }
}

/// Rows the list keeps between the cursor and its top and bottom edges, as
/// Vim's `scrolloff`.
const SCROLL_OFF: usize = 8;

/// The first row a list of `len` rows shows in `height` lines: `top`,
/// scrolled as little as keeps the cursor `SCROLL_OFF` rows from the edges.
pub(super) fn scrolled_top(len: usize, cursor: usize, height: usize, top: usize) -> usize {
    if len <= height || height == 0 {
        return 0;
    }
    let off = SCROLL_OFF.min(height.saturating_sub(1) / 2);
    let lowest = (cursor + off + 1).saturating_sub(height);
    let highest = cursor.saturating_sub(off);
    top.clamp(lowest, highest).min(len - height)
}

/// Rows the cursor can stop on.
pub(super) fn selectable(item: &TreeItem) -> bool {
    row_in_section(item) || matches!(item, TreeItem::SectionHeader(_, _))
}

/// The first row of a project within its section: the first agent below a
/// project header in Agents, or the project's first checkout in Projects.
pub(super) fn project_start(items: &[TreeItem], index: usize) -> bool {
    let previous = index.checked_sub(1).map(|previous| &items[previous]);
    match &items[index] {
        TreeItem::Pane(_) => matches!(
            previous,
            Some(TreeItem::ProjectGroup(_, _) | TreeItem::Workspace(_))
        ),
        TreeItem::Worktree(checkout) => !matches!(previous,
            Some(TreeItem::Worktree(previous))
                if previous.host == checkout.host && previous.root == checkout.root),
        _ => false,
    }
}

/// Rows that belong to a section: agents, checkouts and dormant workspaces.
pub(super) fn row_in_section(item: &TreeItem) -> bool {
    matches!(
        item,
        TreeItem::Pane(_) | TreeItem::Worktree(_) | TreeItem::Dormant(_) | TreeItem::Place(_)
    )
}

pub(super) fn first_pane(items: &[TreeItem]) -> Option<usize> {
    items.iter().position(selectable)
}

pub(super) fn last_pane(items: &[TreeItem]) -> Option<usize> {
    items.iter().rposition(selectable)
}

pub(super) fn next_pane(items: &[TreeItem], from: usize) -> usize {
    for (i, item) in items.iter().enumerate().skip(from + 1) {
        if selectable(item) {
            return i;
        }
    }
    for (i, item) in items.iter().enumerate().take(from.min(items.len())) {
        if selectable(item) {
            return i;
        }
    }
    from
}

pub(super) fn prev_pane(items: &[TreeItem], from: usize) -> usize {
    for i in (0..from).rev() {
        if selectable(&items[i]) {
            return i;
        }
    }
    for i in ((from + 1)..items.len()).rev() {
        if selectable(&items[i]) {
            return i;
        }
    }
    from
}

pub(super) fn nearest_pane(items: &[TreeItem], from: usize) -> usize {
    if items.is_empty() {
        return 0;
    }
    let from = from.min(items.len() - 1);
    if row_in_section(&items[from]) {
        return from;
    }
    for offset in 1..items.len() {
        if from >= offset && row_in_section(&items[from - offset]) {
            return from - offset;
        }
        if from + offset < items.len() && row_in_section(&items[from + offset]) {
            return from + offset;
        }
    }
    first_pane(items).unwrap_or(0)
}
