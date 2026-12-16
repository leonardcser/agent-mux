//! The cursor: which row is selected, how it moves, and the selection
//! each view keeps across runs and rebuilds of its rows.

use agent_mux_config::View;
use agent_mux_core::host::HostId;
use agent_mux_core::pane::{PaneId, PaneKey};

use super::model::{
    CheckoutKey, Kind, Section, TreeItem, first_pane, nearest_pane, next_pane, pane_section,
    prev_pane, row_in_section, scrolled_top, selectable,
};
use super::{App, Effect};
use crate::cache::Selection;

impl App {
    /// Shows `view`, selecting the counterpart of the current row: an agent's
    /// checkout, or an agent in the selected checkout. Without one, the view
    /// returns to its previous selection.
    pub(super) fn switch_view(&mut self, view: View) -> Effect {
        if self.view == view {
            return Effect::None;
        }
        self.visual = None;
        let leaving = self.items.get(self.cursor).cloned();
        let previous = self.hidden_selection.take().or_else(|| {
            (view == View::Agents)
                .then(|| self.saved_pane())
                .flatten()
                .map(TreeItem::Pane)
        });
        let counterpart = match view {
            View::Projects => self
                .current_checkout()
                .or_else(|| {
                    self.current_pane()
                        .map(|pane| CheckoutKey::new(pane.host, &pane.project_root, &pane.checkout))
                })
                .map(TreeItem::Worktree),
            View::Agents => leaving
                .as_ref()
                .and_then(|checkout| self.agent_in(checkout, previous.as_ref())),
        };
        self.hidden_selection = leaving;
        self.wanted = None;
        self.view = view;
        self.pending.clear();
        self.count = 0;
        self.show_help = false;
        match counterpart.or(previous) {
            Some(selected) => self.select_item(selected),
            None => self.focus_startup_session(),
        }
        self.preview_gen += 1;
        self.save_state();
        Effect::Redraw
    }

    /// The agent selected when the list last closed in Agents.
    fn saved_pane(&self) -> Option<PaneKey> {
        let saved = self.view_state.pane.as_ref()?;
        Some(PaneKey {
            host: self.host_named(&saved.host)?,
            id: PaneId::parse(&saved.key)?,
        })
    }

    /// The checkout selected when the list last closed in Projects.
    fn saved_checkout(&self) -> Option<CheckoutKey> {
        let saved = self.view_state.worktree.as_ref()?;
        let host = self.host_named(&saved.host)?;
        self.projects
            .iter()
            .filter(|project| project.host == host)
            .find_map(|project| {
                project
                    .worktrees
                    .iter()
                    .find(|tree| tree.path == saved.key)
                    .map(|tree| CheckoutKey::new(host, &project.root, &tree.path))
            })
    }

    /// `key` on `host`, as the view state saves it.
    pub(super) fn selection(&self, host: HostId, key: String) -> Selection {
        let host = if host == HostId::LOCAL {
            String::new()
        } else {
            self.host(host).host.name.clone()
        };
        Selection { host, key }
    }

    /// Selects `item` and opens its section, or selects the closest row
    /// until `item` appears.
    pub(super) fn select_item(&mut self, item: TreeItem) {
        self.expanded_section = self.item_section(&item);
        self.rebuild_items();
        match self.items.iter().position(|row| *row == item) {
            Some(cursor) => self.select_cursor(cursor, false),
            None => {
                self.cursor = 0;
                self.restore_selection(Some(&item));
                self.wanted = Some(item);
            }
        }
    }

    /// Selects `selected` again after the rows changed. A checkout that is
    /// gone gives way to the closest row of its project, or to the project's
    /// main checkout when no such row is open; anything else to the row now
    /// at its place.
    pub(super) fn restore_selection(&mut self, selected: Option<&TreeItem>) {
        if let Some(cursor) =
            selected.and_then(|selected| self.items.iter().position(|item| item == selected))
        {
            self.cursor = cursor;
            return;
        }
        if let Some(TreeItem::Worktree(checkout)) = selected {
            let same_project = (0..self.items.len())
                .filter(|&i| {
                    matches!(&self.items[i], TreeItem::Worktree(other)
                        if other.host == checkout.host && other.root == checkout.root)
                })
                .min_by_key(|&i| i.abs_diff(self.cursor));
            if let Some(cursor) = same_project {
                self.cursor = cursor;
                return;
            }
            if !checkout.is_main()
                && self
                    .known_projects()
                    .any(|project| checkout.of_project(project))
            {
                self.select_item(TreeItem::Worktree(checkout.main()));
                return;
            }
        }
        self.cursor = nearest_pane(&self.items, self.cursor);
    }

    pub(super) fn focus_startup_session(&mut self) {
        // The finder keeps its own cursor over its matches.
        if self.finder.is_some() {
            return;
        }
        if self.view == View::Projects {
            let saved = self
                .saved_checkout()
                .filter(|checkout| !Section::is(self.checkout_section(checkout), Kind::Stashed))
                .map(TreeItem::Worktree);
            self.expanded_section = saved.as_ref().and_then(|item| self.item_section(item));
            self.rebuild_items();
            match saved.and_then(|saved| self.items.iter().position(|item| *item == saved)) {
                Some(cursor) => self.cursor = cursor,
                None => {
                    let first = self.items.iter().position(|item| {
                        selectable(item)
                            && !matches!(item, TreeItem::SectionHeader(section, _) if section.kind == Kind::Stashed)
                            && !Section::is(self.item_section(item), Kind::Stashed)
                    });
                    if let Some(first) = first {
                        self.select_cursor(first, false);
                    } else {
                        self.cursor = 0;
                    }
                }
            }
            return;
        }
        self.expanded_section = None;
        self.rebuild_items();
        // Prefer unread news, then the last selection, without opening Stashed.
        let unread = self.items.iter().find_map(|item| {
            let TreeItem::Pane(key) = item else {
                return None;
            };
            let pane = &self.panes[key];
            (!pane.stashed && pane.status.is_unread()).then(|| key.clone())
        });
        let saved = self.saved_pane();
        let listed = saved
            .clone()
            .filter(|key| self.panes.get(key).is_some_and(|pane| !pane.stashed));
        // An agent of a host that has not answered yet is selected once it
        // does, unless the cursor moves before.
        if unread.is_none()
            && let Some(saved) = saved.filter(|key| !self.panes.contains_key(key))
        {
            self.wanted = Some(TreeItem::Pane(saved));
        }
        let selected = unread.or(listed).or_else(|| {
            self.all_agent_items()
                .into_iter()
                .find_map(|item| match item {
                    TreeItem::Pane(key) if !self.panes[&key].stashed => Some(key),
                    _ => None,
                })
        });
        if let Some(section) = selected
            .as_ref()
            .and_then(|key| self.panes.get(key))
            .and_then(pane_section)
            && !self.section_is_expanded(section)
        {
            self.expanded_section = Some(section);
            self.rebuild_items();
        }
        self.cursor = selected
            .and_then(|key| self.find_pane(&key))
            .or_else(|| first_pane(&self.items))
            .unwrap_or(0);
    }

    pub(super) fn focus_first_session(&mut self) {
        let first = self
            .items
            .iter()
            .position(|item| matches!(item, TreeItem::Pane(_) | TreeItem::SectionHeader(_, _)))
            .or_else(|| first_pane(&self.items))
            .unwrap_or(0);
        self.select_cursor(first, false);
    }

    pub(super) fn collapse_section(&mut self, section: Section) -> bool {
        if !self.section_is_expanded(section) {
            return false;
        }
        let destination = self
            .items
            .iter()
            .enumerate()
            .find_map(|(index, item)| match item {
                item if row_in_section(item) && self.item_section(item) != Some(section) => {
                    Some(index)
                }
                TreeItem::SectionHeader(other, _) if *other != section => Some(index),
                _ => None,
            });
        if let Some(destination) = destination {
            self.select_cursor(destination, false);
            true
        } else {
            false
        }
    }

    pub(super) fn collapse_unfocused_section(&mut self) {
        let section = self
            .items
            .get(self.cursor)
            .and_then(|item| self.item_section(item));
        if let Some(expanded) = self.expanded_section
            && section != Some(expanded)
        {
            self.expanded_section = None;
            if self.section_is_expanded(expanded) {
                return;
            }
            let selected = self.items.get(self.cursor).cloned();
            self.rebuild_items();
            self.restore_selection(selected.as_ref());
        }
    }

    /// Moves the cursor `steps` selectable rows, as many presses of `j` or
    /// `k` would, stopping at the end of the list.
    pub(super) fn step_cursor(&mut self, steps: usize, backwards: bool) -> Effect {
        for _ in 0..steps {
            let previous = self.cursor;
            let next = if backwards {
                prev_pane(&self.items, previous)
            } else {
                next_pane(&self.items, previous)
            };
            self.select_cursor(next, backwards);
            if next == previous {
                break;
            }
        }
        self.preview_gen += 1;
        Effect::Redraw
    }

    /// Scrolls the list `lines` lines, as Vim's `Ctrl-d` and `Ctrl-u` do,
    /// and moves the cursor as many lines, so it keeps its place on the
    /// screen. A cursor on a line it cannot stop on goes to the next row
    /// below it that it can, or else above.
    pub(super) fn scroll_cursor(&mut self, lines: usize, backwards: bool) -> Effect {
        let len = self.items.len();
        let height = self.list_height();
        let top = scrolled_top(len, self.cursor, height, self.top);
        let (top, target) = if backwards {
            (top.saturating_sub(lines), self.cursor.saturating_sub(lines))
        } else {
            (
                (top + lines).min(len.saturating_sub(height)),
                (self.cursor + lines).min(len.saturating_sub(1)),
            )
        };
        let stop_on = |&index: &usize| selectable(&self.items[index]);
        let stop = if backwards {
            (target..self.cursor)
                .find(stop_on)
                .or_else(|| (0..target).rev().find(stop_on))
        } else {
            (target..len)
                .find(stop_on)
                .or_else(|| (self.cursor + 1..target).rev().find(stop_on))
        };
        let Some(stop) = stop else {
            return Effect::None;
        };
        let line = stop.saturating_sub(top);
        self.select_cursor(stop, false);
        // Opening or closing a section moves the rows around the cursor.
        self.top = self.cursor.saturating_sub(line);
        self.preview_gen += 1;
        Effect::Redraw
    }

    /// The lines of half the list.
    pub(super) fn half_page(&self) -> usize {
        (self.list_height() / 2).max(1)
    }

    pub(super) fn select_cursor(&mut self, cursor: usize, backwards: bool) {
        self.wanted = None;
        self.cursor = cursor;
        // Skip expanded headers when navigating between sessions.
        if let Some(TreeItem::SectionHeader(section, _)) = self.items.get(self.cursor)
            && self.section_is_expanded(*section)
        {
            self.cursor = if backwards {
                prev_pane(&self.items, self.cursor)
            } else {
                next_pane(&self.items, self.cursor)
            };
        }
        if let Some(TreeItem::SectionHeader(section, _)) = self.items.get(self.cursor) {
            let section = *section;
            self.expanded_section = Some(section);
            self.rebuild_items();
            let in_section =
                |item: &TreeItem| row_in_section(item) && self.item_section(item) == Some(section);
            self.cursor = if backwards {
                self.items.iter().rposition(in_section)
            } else {
                self.items.iter().position(in_section)
            }
            .unwrap_or(self.cursor);
        }
        self.collapse_unfocused_section();
    }

    /// Selects `row`, if the list shows it.
    pub(super) fn select_row(&mut self, row: &TreeItem) -> Effect {
        let Some(idx) = self.items.iter().position(|item| item == row) else {
            return Effect::None;
        };
        self.select_cursor(idx, false);
        self.preview_gen += 1;
        Effect::Redraw
    }
}
