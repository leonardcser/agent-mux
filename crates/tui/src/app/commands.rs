//! What keys and clicks do: the built-in commands, the actions, the finder
//! and the confirmations they ask for.

use std::sync::mpsc;
use std::thread;

use anyhow::Context;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use smelt_term::{SplitPane, Surface};

use agent_mux_config::{ActionMode, Builtin, Checkout, View};
use agent_mux_core::ipc::{self};
use agent_mux_core::pane::{Pane, PaneKey, PaneStatus};
use agent_mux_core::tmux::kill_pane;
use agent_mux_core::workspace::Change as WorkspaceChange;

use super::model::{
    CheckoutKey, Hit, Kind, PlaceKey, Section, TreeItem, first_pane, last_pane, nearest_pane,
    pane_section, project_start, selectable, target_checkout,
};
use super::runtime::Msg;
use super::{App, Confirmation, Effect, Finder, FinderBack, Running};
use crate::actions::{self, Action};
use crate::keymap::{Command, Lookup, Stroke};

impl App {
    pub(super) fn handle_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<Msg>) -> Effect {
        // Enter or navigation can arrive in the same burst as the last edit.
        let editing = self.finder.as_ref().is_some_and(|finder| !finder.keys)
            && match key.code {
                KeyCode::Char(c) => {
                    !key.modifiers.contains(KeyModifiers::CONTROL) || matches!(c, 'u' | 'w')
                }
                KeyCode::Backspace => true,
                _ => false,
            };
        let updated = !editing && self.finish_search(true);
        match self.dispatch_key(key, tx) {
            Effect::None if updated => Effect::Redraw,
            effect => effect,
        }
    }

    fn dispatch_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<Msg>) -> Effect {
        if self.confirmation.is_some() {
            return self.handle_confirmation_key(key, tx);
        }
        match &mut self.finder {
            Some(finder) if !finder.keys => return self.handle_finder_key(key),
            // `i` goes back to typing, unless it continues a sequence.
            Some(finder)
                if key.code == KeyCode::Char('i')
                    && key.modifiers.is_empty()
                    && self.pending.is_empty()
                    && self.count == 0 =>
            {
                finder.keys = false;
                return Effect::Redraw;
            }
            _ => {}
        }
        let stroke = Stroke::from(key);
        // Esc gives up a pending sequence or count before it can quit.
        if stroke == Stroke::key(KeyCode::Esc) && (!self.pending.is_empty() || self.count > 0) {
            self.pending.clear();
            self.count = 0;
            return Effect::Redraw;
        }
        if stroke == Stroke::key(KeyCode::Esc) && self.visual.take().is_some() {
            return Effect::Redraw;
        }
        if stroke == Stroke::key(KeyCode::Esc) && self.finder.is_some() {
            return self.close_finder();
        }
        if self.pending.is_empty()
            && let Some(digit) = stroke.digit()
            && (self.count > 0 || digit != 0)
        {
            self.count = self.count.saturating_mul(10).saturating_add(digit as usize);
            return Effect::None;
        }
        let was_pending = !self.pending.is_empty();
        self.pending.push(stroke);
        let mut command = self.keymap.lookup(&self.pending, self.keys_view());
        // A key that breaks a sequence starts over on its own.
        if command == Lookup::Unbound && self.pending.len() > 1 {
            self.pending = vec![stroke];
            command = self.keymap.lookup(&self.pending, self.keys_view());
        }
        let command = match command {
            Lookup::Pending => return Effect::Redraw,
            Lookup::Run(command) => Some(command.clone()),
            Lookup::Unbound => None,
        };
        self.pending.clear();
        let count = std::mem::take(&mut self.count).max(1);
        let action = match command {
            Some(Command::Builtin(Builtin::Find)) if self.finder.is_some() => {
                if let Some(finder) = &mut self.finder {
                    finder.keys = false;
                }
                Effect::Redraw
            }
            Some(Command::Builtin(builtin)) if self.finder.is_some() => {
                self.run_found_builtin(builtin, count, tx)
            }
            Some(Command::Builtin(builtin)) => self.run_builtin(builtin, count, tx),
            // An action runs in one checkout, so it does not take a range.
            Some(Command::Action(_)) if self.visual.take().is_some() => Effect::Redraw,
            Some(Command::Action(action)) => self.run_action(action, tx),
            None => Effect::None,
        };
        // The keys that could follow a sequence go away with it.
        match action {
            Effect::None if was_pending => Effect::Redraw,
            action => action,
        }
    }

    fn handle_confirmation_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<Msg>) -> Effect {
        match key.code {
            KeyCode::Char('y') => {
                match self.confirmation.take() {
                    Some(Confirmation::Action(action, target)) => {
                        self.run_confirmed(*action, target, tx);
                    }
                    Some(Confirmation::Kill(keys)) => self.kill(keys, tx),
                    Some(Confirmation::Remove {
                        worktrees,
                        projects,
                    }) => {
                        for target in worktrees {
                            self.run_confirmed(actions::delete_worktree(), target, tx);
                        }
                        self.forget_projects(&projects);
                    }
                    None => {}
                }
                Effect::Redraw
            }
            KeyCode::Char('n' | 'q') | KeyCode::Esc => {
                self.confirmation = None;
                Effect::Redraw
            }
            _ => Effect::None,
        }
    }

    pub(super) fn handle_mouse(&mut self, surface: &mut Surface, mouse: MouseEvent) -> Effect {
        if self.confirmation.is_some() {
            return Effect::None;
        }
        if let Some(response) = surface.handle_mouse(mouse) {
            self.apply_split_response(&response);
            return Effect::Redraw;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && surface.active_split().is_none()
            && let Some(hit) = self.hits.hit(mouse.column, mouse.row).cloned()
        {
            self.visual = None;
            let (idx, section) = match hit {
                Hit::View(view) => return self.switch_view(view),
                Hit::Pane(key) => (self.find_pane(&key), None),
                Hit::Agent(key) => return self.open_agent(&key),
                Hit::Worktree(checkout) => return self.select_row(&TreeItem::Worktree(checkout)),
                Hit::Dormant(key) => return self.select_row(&TreeItem::Dormant(key)),
                Hit::Place(place) => return self.select_row(&TreeItem::Place(place)),
                Hit::Section(section) => (
                    self.items.iter().position(
                        |item| matches!(item, TreeItem::SectionHeader(s, _) if *s == section),
                    ),
                    Some(section),
                ),
            };
            let Some(idx) = idx else { return Effect::None };
            if let Some(section) = section {
                if !self.section_is_expanded(section) || !self.collapse_section(section) {
                    self.select_cursor(idx, false);
                }
                self.preview_gen += 1;
                return Effect::Redraw;
            }
            self.select_cursor(idx, false);
            return match self.current_pane().map(Pane::key) {
                Some(key) => self.open_agent(&key),
                None => Effect::Redraw,
            };
        }
        Effect::None
    }

    /// The view whose keys act on the selected row: in the finder, the view
    /// the row comes from, so a key does what it does on that row in the
    /// list.
    pub(super) fn keys_view(&self) -> View {
        match (&self.finder, self.items.get(self.cursor)) {
            (Some(_), Some(TreeItem::Pane(_))) => View::Agents,
            (Some(_), Some(TreeItem::Worktree(_))) => View::Projects,
            _ => self.view,
        }
    }

    /// Runs a built-in on the finder's row. The finder lists every row, so
    /// after a change to the row, the cursor stays on it unless it is gone.
    fn run_found_builtin(
        &mut self,
        builtin: Builtin,
        count: usize,
        tx: &mpsc::Sender<Msg>,
    ) -> Effect {
        if !works_in_the_finder(builtin) {
            return Effect::None;
        }
        let moves = matches!(
            builtin,
            Builtin::Down
                | Builtin::Up
                | Builtin::First
                | Builtin::Last
                | Builtin::HalfPageDown
                | Builtin::HalfPageUp
        );
        let selected = self.items.get(self.cursor).cloned().filter(|_| !moves);
        let effect = self.run_builtin(builtin, count, tx);
        if let Some(cursor) =
            selected.and_then(|row| self.items.iter().position(|item| *item == row))
            && cursor != self.cursor
        {
            self.cursor = cursor;
            self.preview_gen += 1;
        }
        effect
    }

    /// Runs a built-in. In a visual range, moves stay in the range's section,
    /// the commands that act on several rows take the whole range, and the
    /// others end it and act on the cursor's row.
    pub(super) fn run_builtin(
        &mut self,
        builtin: Builtin,
        count: usize,
        tx: &mpsc::Sender<Msg>,
    ) -> Effect {
        if self.visual.is_some()
            && let Some(effect) = self.move_in_visual(builtin, count)
        {
            return effect;
        }
        if builtin == Builtin::Visual {
            return self.toggle_visual();
        }
        let ranged = self.visual.is_some();
        if !acts_on_ranges(builtin) {
            self.visual = None;
        }
        let before = changes_marks(builtin).then(|| self.marks_before());
        let effect = self.run_on_targets(builtin, count, tx);
        if let Some(before) = before {
            self.record_change(before);
        }
        // Moved rows stay selected, to move them on.
        if !matches!(builtin, Builtin::MoveDown | Builtin::MoveUp) {
            self.visual = None;
        }
        match effect {
            Effect::None if ranged => Effect::Redraw,
            effect => effect,
        }
    }

    fn run_on_targets(&mut self, builtin: Builtin, count: usize, tx: &mpsc::Sender<Msg>) -> Effect {
        match builtin {
            Builtin::SwitchView => self.switch_view(self.view.other()),
            Builtin::Down | Builtin::Up => self.step_cursor(count, builtin == Builtin::Up),
            Builtin::HalfPageDown | Builtin::HalfPageUp => {
                let lines = count * self.half_page();
                self.scroll_cursor(lines, builtin == Builtin::HalfPageUp)
            }
            Builtin::First => {
                self.select_cursor(first_pane(&self.items).unwrap_or(0), false);
                self.preview_gen += 1;
                Effect::Redraw
            }
            Builtin::Last => {
                self.select_cursor(last_pane(&self.items).unwrap_or(0), true);
                self.preview_gen += 1;
                Effect::Redraw
            }
            Builtin::PrevProject | Builtin::NextProject => {
                let backwards = builtin == Builtin::PrevProject;
                let mut cursor = self.cursor;
                for _ in 0..count {
                    let mut starts =
                        (0..self.items.len()).filter(|&i| project_start(&self.items, i));
                    let next = if backwards {
                        starts.rfind(|&i| i < cursor)
                    } else {
                        starts.find(|&i| i > cursor)
                    };
                    match next {
                        Some(next) => cursor = next,
                        None => break,
                    }
                }
                if cursor == self.cursor {
                    return Effect::None;
                }
                self.select_cursor(cursor, backwards);
                self.preview_gen += 1;
                Effect::Redraw
            }
            Builtin::NextUnread | Builtin::PrevUnread => {
                let backwards = builtin == Builtin::PrevUnread;
                let section = self
                    .items
                    .get(self.cursor)
                    .and_then(|item| self.item_section(item));
                let mut unread = Vec::new();
                let mut working = Vec::new();
                for (index, item) in self.items.iter().enumerate() {
                    let TreeItem::Pane(key) = item else {
                        continue;
                    };
                    let pane = &self.panes[key];
                    if pane_section(pane) != section {
                        continue;
                    }
                    if pane.status.is_unread() {
                        unread.push(index);
                    }
                    if pane.status.is_working() {
                        working.push(index);
                    }
                }
                let candidates = if unread.is_empty() { working } else { unread };
                if candidates.is_empty() {
                    return Effect::None;
                }
                let start = if backwards {
                    candidates
                        .iter()
                        .rposition(|&i| i < self.cursor)
                        .unwrap_or(candidates.len() - 1)
                } else {
                    candidates
                        .iter()
                        .position(|&i| i > self.cursor)
                        .unwrap_or(0)
                };
                let offset = (count - 1) % candidates.len();
                let position = if backwards {
                    (start + candidates.len() - offset) % candidates.len()
                } else {
                    (start + offset) % candidates.len()
                };
                let cursor = candidates[position];
                if cursor == self.cursor {
                    return Effect::None;
                }
                self.select_cursor(cursor, backwards);
                self.preview_gen += 1;
                Effect::Redraw
            }
            Builtin::CollapseSection => {
                let section = self
                    .items
                    .get(self.cursor)
                    .and_then(|item| self.item_section(item));
                if let Some(section) = section
                    && self.collapse_section(section)
                {
                    self.preview_gen += 1;
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
            Builtin::Visual => self.toggle_visual(),
            Builtin::MoveDown | Builtin::MoveUp => {
                self.move_agents(builtin == Builtin::MoveUp, count)
            }
            Builtin::Open if self.current_dormant().is_some() => self.restore_current(),
            Builtin::KillAgent | Builtin::Remove if self.current_dormant().is_some() => {
                self.change_current_dormant(WorkspaceChange::Forget)
            }
            Builtin::Open => self.open_current(),
            Builtin::Find => self.open_finder(),
            Builtin::ToggleRead => self.toggle_read(),
            Builtin::MarkAllRead => self.mark_all_read(),
            Builtin::Stash | Builtin::Unstash if !self.target_checkouts().is_empty() => {
                let checkouts = self.target_checkouts();
                let stashed = builtin == Builtin::Stash
                    && !checkouts
                        .iter()
                        .all(|checkout| Section::is(self.agents_section(checkout), Kind::Stashed));
                if self.set_checkouts_stashed(&checkouts, stashed) {
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
            Builtin::Stash => match self.toggle_stash() {
                Some(_) => {
                    self.save_state();
                    Effect::Redraw
                }
                None => Effect::None,
            },
            Builtin::Unstash => {
                if self.unstash() {
                    self.save_state();
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
            Builtin::Park => self.toggle_parking(),
            Builtin::Undo | Builtin::Redo => {
                if self.undo(builtin == Builtin::Redo) {
                    Effect::Redraw
                } else {
                    Effect::None
                }
            }
            Builtin::KillAgent => self.kill_agents(tx),
            Builtin::Remove => self.remove_checkouts(),
            Builtin::Narrow | Builtin::Widen => {
                let delta = i32::try_from(count).unwrap_or(i32::MAX).saturating_mul(2);
                let delta = if builtin == Builtin::Narrow {
                    -delta
                } else {
                    delta
                };
                if let Some(split) = self.resolved_layout().split(self.sidebar.id())
                    && split.resize(SplitPane::First, delta)
                {
                    self.save_state();
                }
                Effect::Redraw
            }
            Builtin::Help => {
                self.show_help = !self.show_help;
                Effect::Redraw
            }
            Builtin::Quit => {
                self.save_state();
                Effect::Quit
            }
        }
    }

    /// Opens the finder on all rows, and asks the hosts for their
    /// directories again.
    /// Opens the finder over the list, which Esc goes back to.
    pub(super) fn open_finder(&mut self) -> Effect {
        let back = FinderBack::List(self.items.get(self.cursor).cloned());
        self.show_finder(back)
    }

    /// Starts agent-mux in the finder: Esc quits it.
    pub(super) fn start_in_finder(&mut self) {
        self.show_finder(FinderBack::Quit);
    }

    fn show_finder(&mut self, back: FinderBack) -> Effect {
        self.finder = Some(Finder {
            query: String::new(),
            search: Default::default(),
            back,
            keys: false,
        });
        self.places_wanted = true;
        self.show_help = false;
        self.visual = None;
        self.pending.clear();
        self.count = 0;
        self.wanted = None;
        self.items.clear();
        self.rebuild_items();
        self.cursor = 0;
        self.preview_gen += 1;
        Effect::Redraw
    }

    /// Closes the finder and selects the row it opened on again, or quits
    /// when agent-mux opened in the finder.
    fn close_finder(&mut self) -> Effect {
        let Some(finder) = self.finder.take() else {
            return Effect::None;
        };
        match finder.back {
            FinderBack::Quit => return Effect::Quit,
            FinderBack::List(Some(previous)) => self.select_item(previous),
            FinderBack::List(None) => self.focus_startup_session(),
        }
        self.preview_gen += 1;
        Effect::Redraw
    }

    fn handle_finder_key(&mut self, key: KeyEvent) -> Effect {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            // Esc leaves typing for the list's keys, as in Vim.
            KeyCode::Esc => {
                if let Some(finder) = &mut self.finder {
                    finder.keys = true;
                }
                return Effect::Redraw;
            }
            KeyCode::Enter if self.current_dormant().is_some() => return self.restore_current(),
            KeyCode::Enter => return self.open_current(),
            KeyCode::Up => return self.move_found(-1),
            KeyCode::Down => return self.move_found(1),
            KeyCode::Char('p' | 'k') if ctrl => return self.move_found(-1),
            KeyCode::Char('n' | 'j') if ctrl => return self.move_found(1),
            KeyCode::Char('y') if ctrl => return self.copy_found_path(),
            _ => {}
        }
        let Some(finder) = &mut self.finder else {
            return Effect::None;
        };
        let query = &mut finder.query;
        match key.code {
            KeyCode::Char('u') if ctrl => query.clear(),
            KeyCode::Char('w') if ctrl => {
                let kept = query.trim_end().rfind([' ', '/']).map_or(0, |at| at + 1);
                query.truncate(kept);
            }
            KeyCode::Backspace => {
                query.pop();
            }
            KeyCode::Char(c) if !ctrl => query.push(c),
            _ => return Effect::None,
        }
        self.edit_search();
        Effect::Redraw
    }

    /// Moves to the next selectable row up or down, stopping at the ends.
    fn move_found(&mut self, by: isize) -> Effect {
        let next = if by < 0 {
            (0..self.cursor)
                .rev()
                .find(|&at| selectable(&self.items[at]))
        } else {
            (self.cursor + 1..self.items.len()).find(|&at| selectable(&self.items[at]))
        };
        let Some(cursor) = next else {
            return Effect::None;
        };
        self.cursor = cursor;
        self.preview_gen += 1;
        Effect::Redraw
    }

    /// Copies the selected row's directory to the clipboard, through tmux,
    /// and quits.
    fn copy_found_path(&mut self) -> Effect {
        let Some(path) = self
            .items
            .get(self.cursor)
            .and_then(|item| self.item_path(item))
        else {
            return Effect::None;
        };
        if let Err(err) = actions::copy(&path) {
            self.err = Some(format!("{err:#}"));
            return Effect::Redraw;
        }
        self.save_state();
        Effect::Quit
    }

    /// Restores the selected dormant workspace on its host, then opens it.
    fn restore_current(&mut self) -> Effect {
        let Some(key) = self.current_dormant() else {
            return Effect::None;
        };
        if self.restoring.is_some() {
            return Effect::None;
        }
        self.restoring = Some(key.clone());
        self.workspace_changes.push((key, WorkspaceChange::Restore));
        Effect::Redraw
    }

    /// Changes the selected dormant workspace here at once, and queues the
    /// change for its host.
    fn change_current_dormant(&mut self, change: WorkspaceChange) -> Effect {
        let Some(key) = self.current_dormant() else {
            return Effect::None;
        };
        match &change {
            WorkspaceChange::Restore => return self.restore_current(),
            WorkspaceChange::Forget => {
                self.dormant
                    .retain(|(host, workspace)| !(*host == key.host && workspace.name == key.name));
                self.rebuild_items();
                self.wanted = None;
                self.cursor = nearest_pane(&self.items, self.cursor);
                // Forgetting a workspace should not open another section.
                self.collapse_unfocused_section();
                self.preview_gen += 1;
            }
        }
        self.workspace_changes.push((key, change));
        Effect::Redraw
    }

    /// Where an action runs: the selected checkout, which in Agents is the
    /// selected agent's, in the agent's session, or that project's main
    /// checkout. Non-Git agents use their working directory.
    pub(super) fn action_target(&self, checkout: Checkout) -> Option<actions::Target> {
        self.row_target(self.items.get(self.cursor)?, checkout)
    }

    /// Where an action runs for `row`, as [`Self::action_target`] for the
    /// cursor's row.
    fn row_target(&self, row: &TreeItem, checkout: Checkout) -> Option<actions::Target> {
        let mut target = match row {
            TreeItem::Worktree(key) => {
                let (project, tree) = self.worktree(key)?;
                actions::Target {
                    host: self.host(project.host).host.clone(),
                    session: None,
                    dormant: None,
                    path: tree.path.clone(),
                    root: project.root.clone(),
                    branch: tree.branch.clone(),
                    agent: self.usual_agent(&CheckoutKey::new(
                        project.host,
                        &project.root,
                        &project.root,
                    )),
                }
            }
            TreeItem::Pane(key) => {
                let pane = self.panes.get(key)?;
                let path = Some(&pane.checkout)
                    .filter(|checkout| !checkout.is_empty())
                    .unwrap_or(&pane.path);
                let root = Some(&pane.project_root)
                    .filter(|root| !root.is_empty())
                    .unwrap_or(path);
                actions::Target {
                    host: self.host(pane.host).host.clone(),
                    session: Some(pane.session.clone()),
                    dormant: None,
                    path: path.clone(),
                    root: root.clone(),
                    branch: pane.git_branch.clone(),
                    agent: Some(pane.provider.clone()).filter(|provider| !provider.is_empty()),
                }
            }
            TreeItem::Place(place) => self.place_target(place),
            TreeItem::Dormant(key) => {
                let workspace = self.dormant_workspace(key)?;
                actions::Target {
                    dormant: Some(workspace.name.clone()),
                    ..self.place_target(&PlaceKey {
                        host: key.host,
                        path: workspace.path.clone(),
                    })
                }
            }
            _ => return None,
        };
        if target.session.is_none() && target.dormant.is_none() {
            target.dormant = self
                .dormant
                .iter()
                .find(|(host, workspace)| *host == target.host.id && workspace.path == target.root)
                .map(|(_, workspace)| workspace.name.clone());
        }
        if checkout == Checkout::Main && target.path != target.root {
            let main = CheckoutKey::new(target.host.id, &target.root, &target.root);
            target.branch = self
                .main_checkout(&main)
                .map(|(_, tree)| tree.branch)
                .unwrap_or_default();
            target.path = target.root.clone();
        }
        Some(target)
    }

    /// The target of a directory: a checkout of a known project, else a
    /// directory of its own.
    fn place_target(&self, place: &PlaceKey) -> actions::Target {
        let known = self
            .projects
            .iter()
            .filter(|project| project.host == place.host)
            .find_map(|project| {
                let tree = project
                    .worktrees
                    .iter()
                    .find(|tree| tree.path == place.path)?;
                Some((project.root.clone(), tree.branch.clone()))
            });
        let (root, branch) = known.unwrap_or_else(|| (place.path.clone(), String::new()));
        actions::Target {
            host: self.host(place.host).host.clone(),
            session: None,
            dormant: None,
            agent: self.usual_agent(&CheckoutKey::new(place.host, &root, &root)),
            path: place.path.clone(),
            root,
            branch,
        }
    }

    /// Runs `action` in its checkout, after asking when it wants
    /// confirmation.
    fn run_action(&mut self, action: Action, tx: &mpsc::Sender<Msg>) -> Effect {
        let Some(target) = self.action_target(action.checkout) else {
            return Effect::None;
        };
        let checkout = target_checkout(&target);
        if !action.applies_to(&target.path, &target.root) || self.running_in(&checkout).is_some() {
            return Effect::None;
        }
        if action.confirm {
            self.confirmation = Some(Confirmation::Action(Box::new(action), target));
            return Effect::Redraw;
        }
        self.run_confirmed(action, target, tx);
        Effect::None
    }

    fn run_confirmed(&mut self, action: Action, target: actions::Target, tx: &mpsc::Sender<Msg>) {
        let leaves = action.leaves();
        let checkout = target_checkout(&target);
        // A background command shows on its checkout until the list has
        // refreshed after it; other modes run in front of the user.
        if action.mode == ActionMode::Run {
            self.running.push(Running {
                section: self.own_section(&checkout),
                checkout: checkout.clone(),
                description: action.description.clone(),
            });
        }
        let agents: Vec<PaneKey> = if action.stop_agents {
            self.checkout_agents(&checkout).map(Pane::key).collect()
        } else {
            Vec::new()
        };
        for key in &agents {
            if let Some(pane) = self.panes.remove(key) {
                self.pending_unread_changes.remove(key);
                self.pending_kills.insert(key.clone(), pane);
            }
        }
        self.refresh_items();
        let tx = tx.clone();
        thread::spawn(move || {
            let host = &target.host;
            let err = agents
                .iter()
                .try_for_each(|key| kill_pane(host, &key.id))
                .context("stop agents")
                .and_then(|()| actions::run(&action, &target))
                .err()
                .map(|err| format!("{err:#}"));
            // Actions often change git state; refresh before the next draw. A
            // list that is about to close skips it and quits at once, and a
            // copy changes nothing to show.
            if err.is_some() || !leaves && action.mode != ActionMode::Copy {
                let _ = ipc::refresh(host);
            }
            let _ = tx.send(Msg::ActionDone {
                checkout,
                err,
                leaves,
            });
        });
    }

    /// Ends the running state of the action in a checkout.
    pub(super) fn finish_action(&mut self, checkout: &CheckoutKey) {
        self.running.retain(|running| running.checkout != *checkout);
        self.refresh_items();
    }

    /// Stops listing the projects of the main checkouts `mains` that have no
    /// agents. Returns whether there were any.
    pub(super) fn forget_projects(&mut self, mains: &[CheckoutKey]) -> bool {
        let forgotten: Vec<CheckoutKey> = mains
            .iter()
            .map(CheckoutKey::main)
            .filter(|main| !self.has_agents(main))
            .collect();
        if forgotten.is_empty() {
            return false;
        }
        self.pending_forgotten.extend(forgotten);
        self.rebuild_items();
        self.select_cursor(nearest_pane(&self.items, self.cursor), false);
        self.preview_gen += 1;
        self.save_state();
        true
    }

    /// Parks the working agents until they need you, or unparks them when
    /// all of them are parked.
    pub(super) fn toggle_parking(&mut self) -> Effect {
        let working: Vec<PaneKey> = self
            .target_panes()
            .into_iter()
            .filter(|key| {
                let pane = &self.panes[key];
                !pane.stashed && pane.status.is_working()
            })
            .collect();
        let unparked: Vec<PaneKey> = working
            .iter()
            .filter(|key| {
                let pane = &self.panes[*key];
                pane.parked_since.is_none() && pane.park_epoch.is_some()
            })
            .cloned()
            .collect();
        let park = !unparked.is_empty();
        let changed: Vec<PaneKey> = if park {
            unparked
        } else {
            working
                .into_iter()
                .filter(|key| self.panes[key].parked_since.is_some())
                .collect()
        };
        if changed.is_empty() {
            return Effect::None;
        }
        for key in &changed {
            let pane = self.panes.get_mut(key).expect("target agent");
            pane.parked_since = if park { pane.park_epoch } else { None };
            // Parking a session that waits for you acknowledges it.
            if park && pane.status == PaneStatus::WaitingUnread {
                pane.status = PaneStatus::Waiting;
                self.pending_unread_changes.insert(key.clone(), false);
            }
        }
        self.place_after_moving(changed.first().cloned().map(TreeItem::Pane), park);
        self.save_state();
        Effect::Redraw
    }

    /// Stashes the agents, or unstashes them when all of them are stashed.
    /// Returns whether they are stashed now, or none without agents.
    pub(super) fn toggle_stash(&mut self) -> Option<bool> {
        let keys = self.target_panes();
        if keys.is_empty() {
            return None;
        }
        let stashed = !keys.iter().all(|key| self.panes[key].stashed);
        self.set_stashed(&keys, stashed);
        Some(stashed)
    }

    /// Unstashes the stashed agents. Returns whether there were any.
    fn unstash(&mut self) -> bool {
        let keys: Vec<PaneKey> = self
            .target_panes()
            .into_iter()
            .filter(|key| self.panes[key].stashed)
            .collect();
        if keys.is_empty() {
            return false;
        }
        self.set_stashed(&keys, false);
        true
    }

    fn set_stashed(&mut self, keys: &[PaneKey], stashed: bool) {
        for key in keys {
            let pane = self.panes.get_mut(key).expect("target agent");
            pane.stashed = stashed;
            pane.parked_since = None;
        }
        self.place_after_moving(keys.first().cloned().map(TreeItem::Pane), stashed);
    }

    /// Places the cursor after rows moved to another section: near where
    /// they were when they went out of the way, else on `first` of them,
    /// whose section opens.
    pub(super) fn place_after_moving(&mut self, first: Option<TreeItem>, out_of_the_way: bool) {
        let previous_cursor = self.cursor;
        if !out_of_the_way {
            self.expanded_section = first.as_ref().and_then(|row| self.item_section(row));
        }
        self.rebuild_items();
        self.cursor = match first.and_then(|row| self.items.iter().position(|item| *item == row)) {
            Some(cursor) if !out_of_the_way => cursor,
            _ => nearest_pane(&self.items, previous_cursor),
        };
        self.select_cursor(self.cursor, false);
        self.preview_gen += 1;
    }

    /// Stashes or unstashes every agent of the checkouts.
    fn set_checkouts_stashed(&mut self, checkouts: &[CheckoutKey], stashed: bool) -> bool {
        let Some(first) = checkouts.first().cloned() else {
            return false;
        };
        let mut changed = false;
        for pane in self
            .panes
            .values_mut()
            .filter(|pane| checkouts.iter().any(|checkout| checkout.contains(pane)))
        {
            changed |= pane.stashed != stashed;
            pane.stashed = stashed;
            pane.parked_since = None;
        }
        if !changed {
            return false;
        }
        self.place_after_moving(Some(TreeItem::Worktree(first)), stashed);
        self.save_state();
        true
    }

    /// Marks the agents read, or unread when none of them is. Busy agents
    /// stay as they are.
    fn toggle_read(&mut self) -> Effect {
        let keys: Vec<PaneKey> = self
            .target_panes()
            .into_iter()
            .filter(|key| self.panes[key].status != PaneStatus::Busy)
            .collect();
        if keys.is_empty() {
            return Effect::None;
        }
        let unread = !keys.iter().any(|key| self.panes[key].status.is_unread());
        for key in keys {
            let pane = self.panes.get_mut(&key).expect("target agent");
            pane.status = read_status(pane.status, unread);
            self.pending_unread_changes.insert(key, unread);
        }
        self.save_state();
        Effect::Redraw
    }

    pub(super) fn mark_all_read(&mut self) -> Effect {
        let mut changed = Vec::new();
        for p in self.panes.values_mut() {
            let read = match p.status {
                PaneStatus::Unread => PaneStatus::Idle,
                PaneStatus::WaitingUnread => PaneStatus::Waiting,
                _ => continue,
            };
            p.status = read;
            changed.push(p.key());
        }
        if changed.is_empty() {
            return Effect::None;
        }
        for key in changed {
            self.pending_unread_changes.insert(key, false);
        }
        self.save_state();
        Effect::Redraw
    }

    /// Kills the agents, after asking when there are several.
    fn kill_agents(&mut self, tx: &mpsc::Sender<Msg>) -> Effect {
        let keys = self.target_panes();
        match keys.len() {
            0 => return Effect::None,
            1 => self.kill(keys, tx),
            _ => self.confirmation = Some(Confirmation::Kill(keys)),
        }
        Effect::Redraw
    }

    fn kill(&mut self, keys: Vec<PaneKey>, tx: &mpsc::Sender<Msg>) {
        self.remove_panes(&keys);
        for key in keys {
            let host = self.host(key.host).host.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                let err = kill_pane(&host, &key.id).err().map(|e| format!("{e:#}"));
                let _ = tx.send(Msg::PaneKilled { key, err });
            });
        }
    }

    /// Deletes the linked worktrees, with their agents, and forgets the
    /// projects of the main checkouts. Deleting asks first; forgetting alone
    /// does not, as it loses nothing.
    fn remove_checkouts(&mut self) -> Effect {
        let action = actions::delete_worktree();
        let (projects, linked): (Vec<CheckoutKey>, Vec<CheckoutKey>) = self
            .target_checkouts()
            .into_iter()
            .partition(CheckoutKey::is_main);
        let worktrees: Vec<actions::Target> = linked
            .into_iter()
            .filter_map(|checkout| self.row_target(&TreeItem::Worktree(checkout), action.checkout))
            .filter(|target| {
                action.applies_to(&target.path, &target.root)
                    && self.running_in(&target_checkout(target)).is_none()
            })
            .collect();
        if !worktrees.is_empty() {
            self.confirmation = Some(Confirmation::Remove {
                worktrees,
                projects,
            });
            Effect::Redraw
        } else if self.forget_projects(&projects) {
            Effect::Redraw
        } else {
            Effect::None
        }
    }

    /// Opens the selected row: an agent, or the most urgent agent of a
    /// checkout, which its glyph shows. A checkout without agents, and a
    /// directory, open their workspace: the session, made when missing.
    fn open_current(&mut self) -> Effect {
        let pane = match self.items.get(self.cursor) {
            Some(TreeItem::SectionHeader(_, _)) => {
                self.select_cursor(self.cursor, false);
                self.preview_gen += 1;
                return Effect::Redraw;
            }
            Some(TreeItem::Worktree(checkout)) => self.most_urgent_agent(checkout),
            Some(TreeItem::Place(place)) => return self.open_place(place.clone()),
            _ => self.current_pane(),
        };
        match (pane.map(Pane::key), self.current_checkout()) {
            (Some(key), _) => self.open_agent(&key),
            (None, Some(checkout)) => self.open_place(PlaceKey {
                host: checkout.host,
                path: checkout.path,
            }),
            (None, None) => Effect::None,
        }
    }

    /// Opens the workspace of a directory on its host, then shows it.
    fn open_place(&mut self, place: PlaceKey) -> Effect {
        if self.opening.is_some() || self.restoring.is_some() {
            return Effect::None;
        }
        self.opening = Some(place);
        self.open_queued = true;
        Effect::Redraw
    }

    /// Reads the agent, switches tmux to it and quits.
    fn open_agent(&mut self, key: &PaneKey) -> Effect {
        let Some(pane) = self.panes.get(key) else {
            return Effect::None;
        };
        let unread = pane.status.is_unread();
        if let Err(err) = self.host(key.host).host.switch_to_pane(&key.id) {
            self.err = Some(format!("{err:#}"));
            return Effect::Redraw;
        }
        // Opening reads the agent, even one marked unread with Space.
        if unread {
            self.pending_unread_changes.insert(key.clone(), false);
        }
        self.select_opened(key);
        self.save_state();
        Effect::Quit
    }

    /// Selects the agent tmux now shows, in the list's terms: the agent in
    /// Agents, its checkout in Projects. The list starts there next time,
    /// however it was opened: from the list, a checkout or the finder.
    pub(super) fn select_opened(&mut self, key: &PaneKey) {
        let Some(pane) = self.panes.get(key) else {
            return;
        };
        let item = match self.view {
            View::Agents => TreeItem::Pane(key.clone()),
            View::Projects => TreeItem::Worktree(CheckoutKey::new(
                key.host,
                &pane.project_root,
                &pane.checkout,
            )),
        };
        self.finder = None;
        self.select_item(item);
    }
}

/// The status of an agent that is not busy once it is read, or unread.
pub(super) fn read_status(status: PaneStatus, unread: bool) -> PaneStatus {
    match (status.is_waiting(), unread) {
        (true, true) => PaneStatus::WaitingUnread,
        (true, false) => PaneStatus::Waiting,
        (false, true) => PaneStatus::Unread,
        (false, false) => PaneStatus::Idle,
    }
}

/// Whether a built-in changes the marks that undo takes back.
fn changes_marks(builtin: Builtin) -> bool {
    matches!(
        builtin,
        Builtin::ToggleRead
            | Builtin::MarkAllRead
            | Builtin::Stash
            | Builtin::Unstash
            | Builtin::Park
    )
}

/// Whether a built-in acts on every row of a visual range.
fn acts_on_ranges(builtin: Builtin) -> bool {
    matches!(
        builtin,
        Builtin::ToggleRead
            | Builtin::Stash
            | Builtin::Unstash
            | Builtin::Park
            | Builtin::MoveDown
            | Builtin::MoveUp
            | Builtin::KillAgent
            | Builtin::Remove
    )
}

/// Whether a built-in works in the finder in key mode. The finder lists
/// rows without views, projects or sections, and in an order of its own, so
/// the built-ins that move between those, or move rows, do not.
pub(super) fn works_in_the_finder(builtin: Builtin) -> bool {
    !matches!(
        builtin,
        Builtin::SwitchView
            | Builtin::Visual
            | Builtin::MoveDown
            | Builtin::MoveUp
            | Builtin::PrevProject
            | Builtin::NextProject
            | Builtin::NextUnread
            | Builtin::PrevUnread
            | Builtin::CollapseSection
    )
}
