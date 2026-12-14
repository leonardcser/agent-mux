//! What the lists show: the rows of Agents, Projects and the finder, built
//! from the panes, projects and workspaces of every host.

use std::collections::HashMap;

use agent_mux_config::View;
use agent_mux_core::host::HostId;
use agent_mux_core::pane::{Pane, PaneKey};
use agent_mux_core::paths::shorten_home;
use agent_mux_core::state::{CachedProject, CachedSession, CachedWorktree};
use agent_mux_core::workspace::Workspace;

use super::model::{CheckoutKey, Kind, PlaceKey, Section, TreeItem, WorkspaceKey, pane_section};
use super::sidebar::{display_width, pane_label, urgency};
use super::{App, Running};
use crate::finder::{Candidate, Group, Tier};
use crate::summary::{self};

impl App {
    pub(super) fn rebuild_items(&mut self) {
        if self.view == View::Agents {
            let mut project_win_width: HashMap<(HostId, String), usize> = HashMap::new();
            for p in self.panes.values() {
                if !p.project_root.is_empty() {
                    let width = display_width(&pane_label(p));
                    project_win_width
                        .entry((p.host, p.project_root.clone()))
                        .and_modify(|current| *current = (*current).max(width))
                        .or_insert(width);
                }
            }
            self.project_win_width = project_win_width;
        }
        if self.finder.is_some() {
            self.rebuild_search();
            return;
        }
        self.items = match self.view {
            View::Agents => self.agent_items(false),
            View::Projects => self.project_items(),
        };
        self.push_dormant_items();
    }

    /// Rebuilds the rows after a local change, keeping the selected row, or
    /// the row now at its place when it is gone.
    pub(super) fn refresh_items(&mut self) {
        let selected = self.items.get(self.cursor).cloned();
        self.follow_into_section(selected.as_ref());
        self.rebuild_items();
        self.restore_selection(selected.as_ref());
        if self.items.get(self.cursor) != selected.as_ref() {
            self.preview_gen += 1;
        }
        self.keep_visual_valid();
    }

    /// The dormant workspaces of all hosts, last in both views.
    fn push_dormant_items(&mut self) {
        if self.dormant.is_empty() {
            return;
        }
        let section = Section::new(Kind::Dormant);
        if !self.items.is_empty() {
            self.items.push(TreeItem::SectionSpacer);
        }
        self.items
            .push(TreeItem::SectionHeader(section, self.dormant.len()));
        if self.section_is_expanded(section) {
            let rows = self.dormant.iter().map(|(host, workspace)| {
                TreeItem::Dormant(WorkspaceKey {
                    host: *host,
                    name: workspace.name.clone(),
                })
            });
            self.items.extend(rows);
        }
    }

    pub(super) fn dormant_workspace(&self, key: &WorkspaceKey) -> Option<&Workspace> {
        self.dormant
            .iter()
            .find(|(host, workspace)| *host == key.host && workspace.name == key.name)
            .map(|(_, workspace)| workspace)
    }

    pub(super) fn current_dormant(&self) -> Option<WorkspaceKey> {
        match self.items.get(self.cursor) {
            Some(TreeItem::Dormant(key)) => Some(key.clone()),
            _ => None,
        }
    }

    /// The directory a row stands for, and its host.
    pub(super) fn item_place(&self, item: &TreeItem) -> Option<PlaceKey> {
        let (host, path) = match item {
            TreeItem::Pane(key) => {
                let pane = self.panes.get(key)?;
                let path = Some(&pane.checkout)
                    .filter(|checkout| !checkout.is_empty())
                    .unwrap_or(&pane.path);
                (pane.host, path.clone())
            }
            TreeItem::Worktree(checkout) => (checkout.host, checkout.path.clone()),
            TreeItem::Dormant(key) => (key.host, self.dormant_workspace(key)?.path.clone()),
            TreeItem::Place(place) => return Some(place.clone()),
            _ => return None,
        };
        Some(PlaceKey { host, path })
    }

    pub(super) fn item_path(&self, item: &TreeItem) -> Option<String> {
        self.item_place(item).map(|place| place.path)
    }

    /// The text a finder row shows and the query matches: the host of
    /// another machine, the directory with `~` for home, and an agent's
    /// window.
    pub(super) fn found_text(&self, item: &TreeItem) -> String {
        let Some(place) = self.item_place(item) else {
            return String::new();
        };
        let mut text = String::new();
        if place.host != HostId::LOCAL {
            text.push_str(&self.host(place.host).host.name);
            text.push(':');
        }
        text.push_str(&shorten_home(&place.path));
        if let TreeItem::Pane(key) = item
            && let Some(pane) = self.panes.get(key)
        {
            text.push_str("  ");
            text.push_str(&pane_label(pane));
        }
        text
    }

    /// The searchable rows, independent of the query and its host filter.
    pub(super) fn candidates(
        &self,
    ) -> impl FnOnce() -> Vec<super::search::Row> + Send + 'static + use<> {
        let mut rows: Vec<(TreeItem, Tier)> = Vec::new();
        let mut agents: Vec<&Pane> = self.panes.values().collect();
        agents.sort_by_key(|pane| (pane.host, pane.stashed, pane.order));
        rows.extend(
            agents
                .iter()
                .map(|pane| (TreeItem::Pane(pane.key()), Tier::Open)),
        );
        let mut listed: std::collections::HashSet<(HostId, String)> = Default::default();
        let mut projects: Vec<&CachedProject> = self.known_projects().collect();
        projects.sort_by(|a, b| a.host.cmp(&b.host).then(a.short.cmp(&b.short)));
        for project in projects {
            for tree in &project.worktrees {
                let checkout = CheckoutKey::new(project.host, &project.root, &tree.path);
                let open =
                    self.checkout_agents(&checkout).next().is_some() || self.has_session(&checkout);
                listed.insert((project.host, tree.path.clone()));
                rows.push((
                    TreeItem::Worktree(checkout),
                    if open { Tier::Open } else { Tier::Recent },
                ));
            }
        }
        for (host, workspace) in &self.dormant {
            listed.insert((*host, workspace.path.clone()));
            rows.push((
                TreeItem::Dormant(WorkspaceKey {
                    host: *host,
                    name: workspace.name.clone(),
                }),
                Tier::Dormant,
            ));
        }
        let mut hosts: Vec<_> = self
            .places
            .iter()
            .map(|(&id, places)| {
                let prefix = if id == HostId::LOCAL {
                    String::new()
                } else {
                    format!("{}:", self.host(id).host.name)
                };
                (id, prefix, places.clone())
            })
            .collect();
        hosts.sort_by_key(|(id, _, _)| *id);
        let recency: HashMap<(HostId, &str), usize> = self
            .places
            .iter()
            .flat_map(|(host, places)| {
                places
                    .recent
                    .iter()
                    .enumerate()
                    .map(|(rank, dir)| ((*host, dir.as_str()), rank))
            })
            .collect();
        let mut candidates: Vec<_> = rows
            .into_iter()
            .map(|(item, tier)| {
                let place = self.item_place(&item);
                Candidate {
                    text: self.found_text(&item),
                    recency: place
                        .as_ref()
                        .and_then(|p| recency.get(&(p.host, p.path.as_str())).copied()),
                    group: match item {
                        TreeItem::Pane(_) => Group::Agent,
                        _ => Group::Place,
                    },
                    key: (place.map(|p| p.host), item),
                    tier,
                }
            })
            .collect();
        // The directory list can dwarf all other rows. Capture only shared
        // snapshots here and build its searchable text on the search thread.
        move || {
            for (host, prefix, places) in hosts {
                let recent = places
                    .recent
                    .iter()
                    .enumerate()
                    .map(|(i, path)| (path, Some(i)));
                let found = places.found.iter().map(|path| (path, None));
                for (path, recency) in recent.chain(found) {
                    if listed.insert((host, path.clone())) {
                        let place = PlaceKey {
                            host,
                            path: path.clone(),
                        };
                        candidates.push(Candidate {
                            key: (Some(host), TreeItem::Place(place)),
                            group: Group::Place,
                            tier: if recency.is_some() {
                                Tier::Recent
                            } else {
                                Tier::Found
                            },
                            text: format!("{prefix}{}", shorten_home(path)),
                            recency,
                        });
                    }
                }
            }
            candidates
        }
    }

    /// The machine a finder query names before a colon, as `dev` in
    /// `dev:app`, and the rest of the query. A query that names no machine
    /// is all kept.
    pub(super) fn host_filter<'q>(&self, query: &'q str) -> (Option<HostId>, &'q str) {
        let found = query.split_once(':').and_then(|(name, rest)| {
            let host = self.hosts.iter().find(|state| state.host.name == name)?;
            Some((Some(host.host.id), rest))
        });
        found.unwrap_or((None, query))
    }

    fn project_items(&self) -> Vec<TreeItem> {
        let mut projects: Vec<_> = self.known_projects().collect();
        projects.sort_by(|a, b| {
            a.short
                .cmp(&b.short)
                .then(a.host.cmp(&b.host))
                .then(a.root.cmp(&b.root))
        });
        let mut items = Vec::new();
        for section in [
            None,
            Some(Section::new(Kind::Stashed)),
            Some(Section::new(Kind::Idle)),
        ] {
            let groups: Vec<(&CachedProject, Vec<CheckoutKey>)> = projects
                .iter()
                .map(|project| {
                    let trees = project
                        .worktrees
                        .iter()
                        .map(|tree| CheckoutKey::new(project.host, &project.root, &tree.path))
                        .filter(|checkout| self.checkout_section(checkout) == section)
                        .collect::<Vec<_>>();
                    (*project, trees)
                })
                .filter(|(_, trees)| !trees.is_empty())
                .collect();
            if let Some(section) = section {
                let count = groups.iter().map(|(_, trees)| trees.len()).sum();
                if count == 0 {
                    continue;
                }
                if !items.is_empty() {
                    items.push(TreeItem::SectionSpacer);
                }
                items.push(TreeItem::SectionHeader(section, count));
                if !self.section_is_expanded(section) {
                    continue;
                }
            }
            // The main checkout heads its project, with the linked worktrees
            // below it. Without it in the section, a header names the project.
            for (project, mut trees) in groups {
                trees.sort_by_key(|checkout| !checkout.is_main());
                if !trees[0].is_main() {
                    items.push(TreeItem::ProjectHeader(CheckoutKey::new(
                        project.host,
                        &project.root,
                        &project.root,
                    )));
                }
                items.extend(trees.into_iter().map(TreeItem::Worktree));
            }
        }
        items
    }

    /// The agents of all hosts by section, each project's under its header.
    /// Within a section, this machine's projects come first, then each
    /// host's in the order of the config.
    fn agent_items(&self, expand_sections: bool) -> Vec<TreeItem> {
        let panes: Vec<&Pane> = self.panes.values().collect();
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        enum GroupKey {
            Project(HostId, String),
            Workspace(HostId, String),
        }

        struct Group<'a> {
            key: GroupKey,
            header: PaneKey,
            sort_order: usize,
            panes: Vec<&'a Pane>,
        }

        let mut items = Vec::new();
        for section in [
            None,
            Some(Section::new(Kind::Parked)),
            Some(Section::new(Kind::Stashed)),
        ] {
            if let Some(section) = section {
                let count = panes
                    .iter()
                    .filter(|p| pane_section(p) == Some(section))
                    .count();
                if count == 0 {
                    continue;
                }
                if !items.is_empty() {
                    items.push(TreeItem::SectionSpacer);
                }
                items.push(TreeItem::SectionHeader(section, count));
                if !expand_sections && !self.section_is_expanded(section) {
                    continue;
                }
            }
            let mut groups: Vec<Group<'_>> = Vec::new();
            let mut group_index: HashMap<GroupKey, usize> = HashMap::new();
            for p in panes.iter().copied().filter(|p| pane_section(p) == section) {
                let key = if !p.project_root.is_empty() {
                    GroupKey::Project(p.host, p.project_root.clone())
                } else {
                    GroupKey::Workspace(p.host, p.path.clone())
                };
                if let Some(&idx) = group_index.get(&key) {
                    let group = &mut groups[idx];
                    if p.order < group.sort_order {
                        group.sort_order = p.order;
                        group.header = p.key();
                    }
                    group.panes.push(p);
                } else {
                    group_index.insert(key.clone(), groups.len());
                    groups.push(Group {
                        key,
                        header: p.key(),
                        sort_order: p.order,
                        panes: vec![p],
                    });
                }
            }

            // Orders of panes on different hosts do not compare.
            let host = |key: &GroupKey| match key {
                GroupKey::Project(host, _) | GroupKey::Workspace(host, _) => *host,
            };
            groups.sort_by(|a, b| {
                host(&a.key)
                    .cmp(&host(&b.key))
                    .then(a.sort_order.cmp(&b.sort_order))
                    .then(a.key.cmp(&b.key))
            });
            for mut group in groups {
                group
                    .panes
                    .sort_by(|a, b| a.order.cmp(&b.order).then(a.target.cmp(&b.target)));
                items.push(match group.key {
                    GroupKey::Project(host, root) => {
                        TreeItem::ProjectGroup(section, CheckoutKey::new(host, &root, &root))
                    }
                    GroupKey::Workspace(..) => TreeItem::Workspace(group.header),
                });
                items.extend(group.panes.into_iter().map(|p| TreeItem::Pane(p.key())));
            }
        }
        items
    }

    /// Every agent row of every host, closed sections included.
    pub(super) fn all_agent_items(&self) -> Vec<TreeItem> {
        self.agent_items(true)
    }

    /// The agent to show for a checkout: `previous` if it runs there,
    /// otherwise the first one in sidebar order, closed sections included.
    pub(super) fn agent_in(
        &self,
        checkout: &TreeItem,
        previous: Option<&TreeItem>,
    ) -> Option<TreeItem> {
        let TreeItem::Worktree(checkout) = checkout else {
            return None;
        };
        let runs_there = |item: &TreeItem| {
            matches!(item, TreeItem::Pane(key)
                if self.panes.get(key).is_some_and(|pane| checkout.contains(pane)))
        };
        previous
            .filter(|item| runs_there(item))
            .cloned()
            .or_else(|| self.agent_items(true).into_iter().find(runs_there))
    }

    pub(super) fn checkout_agents(&self, checkout: &CheckoutKey) -> impl Iterator<Item = &Pane> {
        let checkout = checkout.clone();
        self.panes
            .values()
            .filter(move |pane| checkout.contains(pane))
    }

    /// The checkout's agent that needs you most, first in sidebar order on
    /// a tie. Its glyph marks the checkout, and Enter opens it.
    pub(super) fn most_urgent_agent(&self, checkout: &CheckoutKey) -> Option<&Pane> {
        self.checkout_agents(checkout)
            .min_by_key(|pane| (urgency(pane), pane.order))
    }

    /// A checkout's agents in sidebar order.
    pub(super) fn checkout_rows(&self, checkout: &CheckoutKey) -> Vec<&Pane> {
        let mut panes: Vec<&Pane> = self.checkout_agents(checkout).collect();
        panes.sort_by_key(|pane| pane.order);
        panes
    }

    /// The Git checkout whose summary the preview shows, if any. A linked
    /// worktree is compared with its main checkout's branch.
    pub(super) fn summary_request(&self) -> Option<summary::Request> {
        if self.confirmation.is_some() || self.show_help {
            return None;
        }
        let checkout = self.current_checkout()?;
        let (_, tree) = self.worktree(&checkout)?;
        if tree.branch.is_empty() {
            return None;
        }
        let base = (!checkout.is_main())
            .then(|| self.worktree(&checkout.main()))
            .flatten()
            .map(|(_, main)| main.branch.clone())
            .filter(|branch| !branch.is_empty() && branch != "detached");
        Some(summary::Request {
            host: self.host(checkout.host).host.clone(),
            path: tree.path.clone(),
            base,
        })
    }

    /// Where a checkout is listed. A checkout with agents follows them. The
    /// main checkout and checkouts without agents join the most active
    /// checkout of their project, so a project stays together; only projects
    /// without agents are idle.
    pub(super) fn checkout_section(&self, checkout: &CheckoutKey) -> Option<Section> {
        let own = self.own_section(checkout);
        if !checkout.is_main() && !Section::is(own, Kind::Idle) {
            return own;
        }
        let Some(project) = self
            .projects
            .iter()
            .find(|project| checkout.of_project(project))
        else {
            return own;
        };
        project
            .worktrees
            .iter()
            .map(|tree| {
                self.own_section(&CheckoutKey::new(checkout.host, &checkout.root, &tree.path))
            })
            .min_by_key(|section| match section.map(|section| section.kind) {
                None => 0,
                Some(Kind::Parked) => 1,
                Some(Kind::Stashed) => 2,
                Some(Kind::Idle) => 3,
                Some(Kind::Dormant) => 4,
            })
            .unwrap_or(own)
    }

    /// A checkout's own section. While an action runs there, it stays where
    /// it was when the action started.
    pub(super) fn own_section(&self, checkout: &CheckoutKey) -> Option<Section> {
        match self.running_in(checkout) {
            Some(running) => running.section,
            None => self.agents_section(checkout),
        }
    }

    pub(super) fn running_in(&self, checkout: &CheckoutKey) -> Option<&Running> {
        self.running
            .iter()
            .find(|running| running.checkout == *checkout)
    }

    /// A checkout's state by its agents: active while one of them is not
    /// stashed, stashed when all are. Without agents, it is active while a
    /// session runs there, else idle.
    pub(super) fn agents_section(&self, checkout: &CheckoutKey) -> Option<Section> {
        let mut agents = self.checkout_agents(checkout).peekable();
        if agents.peek().is_none() {
            (!self.has_session(checkout)).then_some(Section::new(Kind::Idle))
        } else if agents.all(|pane| pane.stashed) {
            Some(Section::new(Kind::Stashed))
        } else {
            None
        }
    }

    pub(super) fn item_section(&self, item: &TreeItem) -> Option<Section> {
        match item {
            TreeItem::Pane(key) => self.panes.get(key).and_then(pane_section),
            TreeItem::Worktree(checkout) => self.checkout_section(checkout),
            TreeItem::Dormant(_) => Some(Section::new(Kind::Dormant)),
            _ => None,
        }
    }

    pub(super) fn item_exists(&self, item: &TreeItem) -> bool {
        match item {
            TreeItem::Pane(key) => self.panes.contains_key(key),
            TreeItem::Worktree(checkout) => self.worktree(checkout).is_some(),
            TreeItem::Dormant(key) => self.dormant_workspace(key).is_some(),
            TreeItem::Place(_) => self.finder.is_some(),
            _ => false,
        }
    }

    /// Opens the section that `selected` is in now, so a row that moved to
    /// another section stays selected.
    pub(super) fn follow_into_section(&mut self, selected: Option<&TreeItem>) {
        if let Some(item) = selected.filter(|item| self.item_exists(item)) {
            self.expanded_section = self.item_section(item);
        }
    }

    /// Sections open only while the cursor is in them.
    pub(super) fn section_is_expanded(&self, section: Section) -> bool {
        self.expanded_section == Some(section)
    }

    pub(super) fn worktree(
        &self,
        checkout: &CheckoutKey,
    ) -> Option<(&CachedProject, &CachedWorktree)> {
        let project = self
            .projects
            .iter()
            .find(|project| checkout.of_project(project))?;
        Some((
            project,
            project
                .worktrees
                .iter()
                .find(|tree| tree.path == checkout.path)?,
        ))
    }

    /// A project's main checkout, from the project cache or, until the cache
    /// knows the project, from one of its agents.
    pub(super) fn main_checkout(
        &self,
        main: &CheckoutKey,
    ) -> Option<(CachedProject, CachedWorktree)> {
        if let Some((project, tree)) = self.worktree(main) {
            return Some((project.clone(), tree.clone()));
        }
        let pane = self
            .panes
            .values()
            .find(|pane| pane.host == main.host && pane.project_root == main.root)?;
        let tree = CachedWorktree {
            path: main.root.clone(),
            branch: pane.project_branch.clone(),
            dirty: pane.project_dirty,
            ..CachedWorktree::default()
        };
        let project = CachedProject {
            host: main.host,
            root: main.root.clone(),
            short: pane.project_short.clone(),
            worktrees: vec![tree.clone()],
        };
        Some((project, tree))
    }

    /// The selected checkout row.
    pub(super) fn current_checkout(&self) -> Option<CheckoutKey> {
        match self.items.get(self.cursor)? {
            TreeItem::Worktree(checkout) => Some(checkout.clone()),
            _ => None,
        }
    }

    pub(super) fn current_worktree(&self) -> Option<(&CachedProject, &CachedWorktree)> {
        let TreeItem::Worktree(checkout) = self.items.get(self.cursor)? else {
            return None;
        };
        self.worktree(checkout)
    }

    pub(super) fn current_pane(&self) -> Option<&Pane> {
        match self.items.get(self.cursor)? {
            TreeItem::Pane(key) => self.panes.get(key),
            _ => None,
        }
    }

    pub(super) fn known_projects(&self) -> impl Iterator<Item = &CachedProject> {
        self.projects.iter().filter(|project| {
            let main = CheckoutKey::new(project.host, &project.root, &project.root);
            (self
                .host(project.host)
                .ui_state
                .projects
                .contains(&project.root)
                || self.has_agents(&main)
                || self.project_has_session(&main))
                && !self.pending_forgotten.contains(&main)
        })
    }

    /// The session that starts in the checkout.
    fn checkout_session(&self, checkout: &CheckoutKey) -> Option<&CachedSession> {
        self.sessions
            .iter()
            .find(|(host, session)| {
                *host == checkout.host
                    && session.project_root == checkout.root
                    && session.checkout == checkout.path
            })
            .map(|(_, session)| session)
    }

    pub(super) fn has_session(&self, checkout: &CheckoutKey) -> bool {
        self.checkout_session(checkout).is_some()
    }

    /// Whether a session runs in a checkout of the main checkout `main`.
    fn project_has_session(&self, main: &CheckoutKey) -> bool {
        self.sessions
            .iter()
            .any(|(host, session)| *host == main.host && session.project_root == main.root)
    }

    /// Whether any agent runs in the project of the main checkout `main`.
    pub(super) fn has_agents(&self, main: &CheckoutKey) -> bool {
        self.panes
            .values()
            .any(|pane| pane.host == main.host && pane.project_root == main.root)
    }

    /// The agent new agents in a project start: the one most of its agents
    /// run, else the one most agents on its host run. Ties go to the oldest
    /// agent.
    pub(super) fn usual_agent(&self, main: &CheckoutKey) -> Option<String> {
        let most_used = |in_project: bool| {
            let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
            for pane in self.panes.values().filter(|pane| pane.host == main.host) {
                if pane.provider.is_empty() || (in_project && pane.project_root != main.root) {
                    continue;
                }
                let entry = counts.entry(&pane.provider).or_insert((0, usize::MAX));
                entry.0 += 1;
                entry.1 = entry.1.min(pane.order);
            }
            counts
                .into_iter()
                .max_by_key(|(_, (count, order))| (*count, std::cmp::Reverse(*order)))
                .map(|(provider, _)| provider.to_string())
        };
        most_used(true).or_else(|| most_used(false))
    }
}
