//! Drawing the list: the tabs, the finder's prompt, and the rows of
//! agents, checkouts, workspaces and directories.

use std::io::{self, Write};

use smelt_term::Surface;
use smelt_term::geometry::Rect;
use smelt_term::grid::{Color, GridSlice, Style};

use agent_mux_config::View;
use agent_mux_core::host::HostId;
use agent_mux_core::pane::{Pane, PaneStatus};
use agent_mux_core::provider::Provider;
use agent_mux_core::state::CachedWorktree;

use super::model::{Hit, Kind, Section, TreeItem, WorkspaceKey, scrolled_top, selectable};
use super::preview::render_preview;
use super::{App, PREVIEW, Running, SIDEBAR, STATUS_LINE};

pub(super) fn render<W: Write>(
    surface: &mut Surface,
    app: &mut App,
    out: &mut W,
) -> io::Result<()> {
    app.hits.clear();
    surface.set_layout(app.layout());
    surface.render(out, |id, slice| {
        if id == SIDEBAR {
            render_sidebar(slice, app);
        } else if id == PREVIEW {
            render_preview(slice, app);
        } else if id == STATUS_LINE
            && let Some(line) = &app.status_line
        {
            slice.put_line(0, 0, line);
        }
    })?;
    Ok(())
}

/// The hidden terminal caret rests on the selected row, or on the finder's
/// cursor while typing, so the terminal shows dead-key and input-method
/// preedit text there instead of wherever the last frame stopped writing.
pub(super) fn render_sidebar(slice: &mut GridSlice<'_>, app: &mut App) {
    render_sidebar_rows(slice, app);
    if let Some(finder) = &app.finder {
        let matches = app.items.iter().filter(|item| selectable(item)).count();
        render_finder_prompt(slice, &finder.query, finder.keys, matches);
    } else {
        render_tabs(slice, app);
    }
}

/// The finder's query on the top row, with a cursor while typing, and the
/// number of matches on the right. In key mode, where keys act on the row,
/// the query is grey and a badge names the mode.
fn render_finder_prompt(slice: &mut GridSlice<'_>, query: &str, keys: bool, matches: usize) {
    let end = if keys {
        put_mode_badge(slice, "NORMAL", Color::Cyan)
    } else {
        slice.width()
    };
    let count = format!("{matches} ");
    let count_col = end.saturating_sub(display_width(&count) as u16);
    slice.put_str(count_col, 0, &count, Style::new().fg(Color::DarkGrey));
    let avail = usize::from(count_col).saturating_sub(4);
    // The end of a long query stays in sight, as it is where one types.
    let mut shown = query.to_string();
    while display_width(&shown) > avail {
        shown.remove(0);
    }
    let query_style = if keys {
        Style::new().fg(Color::DarkGrey)
    } else {
        Style::new().fg(Color::White)
    };
    let mut col = slice.put_str(0, 0, " /", Style::new().fg(Color::Yellow).bold());
    col = slice.put_str(col, 0, " ", Style::new());
    col = slice.put_str(col, 0, &shown, query_style);
    if !keys {
        slice.put_str(col, 0, " ", Style::new().bg(Color::Grey));
        slice.set_terminal_cursor_position(col, 0);
    }
}

fn render_tabs(slice: &mut GridSlice<'_>, app: &mut App) {
    let origin = slice.grid_rect();
    for (view, label, col) in [
        (View::Agents, " Agents ", 0),
        (View::Projects, " Projects ", 8),
    ] {
        let style = if app.view == view {
            Style::new().fg(Color::White).bg(Color::DarkGrey).bold()
        } else {
            Style::new().fg(Color::DarkGrey)
        };
        slice.put_str(col, 0, label, style);
        app.hits.record_local(
            origin,
            Rect::new(col, 0, label.len() as u16, 1),
            Hit::View(view),
        );
    }
    if app.visual.is_some() {
        put_mode_badge(slice, "VISUAL", Color::Yellow);
    }
}

/// Shows a mode at the right end of the top row, and returns its column.
fn put_mode_badge(slice: &mut GridSlice<'_>, mode: &str, color: Color) -> u16 {
    let badge = format!(" {mode} ");
    let col = slice.width().saturating_sub(display_width(&badge) as u16);
    slice.put_str(
        col,
        0,
        &badge,
        Style::new().fg(Color::Black).bg(color).bold(),
    );
    col
}

impl App {
    /// The error the sidebar shows below the list, if any.
    fn sidebar_error(&self) -> Option<String> {
        self.daemon_err
            .clone()
            .or_else(|| self.err.clone())
            .or_else(|| {
                self.hosts.iter().find_map(|state| {
                    let err = state.err.as_ref()?;
                    Some(format!("{} unreachable: {err}", state.host.name))
                })
            })
    }

    /// The lines of the list, below the tabs and above any error.
    pub(super) fn list_height(&self) -> usize {
        let sidebar = self
            .height
            .saturating_sub(u16::from(self.status_line.is_some()));
        list_height(sidebar, self.sidebar_error().is_some())
    }
}

/// The lines below the list that show an error.
fn error_height(sidebar: u16, error: bool) -> u16 {
    if error {
        sidebar.saturating_sub(1).min(3)
    } else {
        0
    }
}

fn list_height(sidebar: u16, error: bool) -> usize {
    usize::from(
        sidebar
            .saturating_sub(error_height(sidebar, error))
            .saturating_sub(1),
    )
}

fn render_sidebar_rows(slice: &mut GridSlice<'_>, app: &mut App) {
    let err = app.sidebar_error();
    let status_top = slice.height() - error_height(slice.height(), err.is_some());
    let list_height = list_height(slice.height(), err.is_some());
    if let Some(err) = err {
        let message = format!("Error: {err}");
        let style = Style::new().fg(Color::Red);
        let mut remaining = message.as_str();
        for row in status_top..slice.height() {
            let line = smelt_term::grid::truncate_width(remaining, slice.width());
            if line.is_empty() {
                break;
            }
            slice.put_str(0, row, &line, style);
            remaining = &remaining[line.len()..];
        }
    }
    if app.items.is_empty() {
        if list_height > 1 && app.loading_since.is_none() {
            let message = match app.view {
                _ if app.finder.is_some() => "No matches",
                View::Agents => "No active agents",
                View::Projects => "No known projects",
            };
            slice.put_str(2, 1, message, Style::new().fg(Color::DarkGrey));
        }
        return;
    }
    app.top = scrolled_top(app.items.len(), app.cursor, list_height, app.top);
    let start = app.top;
    let end = (start + list_height).min(app.items.len());
    let origin = slice.grid_rect();
    let width = slice.width();
    let mut highlights = app
        .finder
        .as_ref()
        .map(|finder| crate::finder::Highlights::new(&finder.search.displayed));
    for (row, idx) in (start..end).enumerate() {
        match highlights
            .as_mut()
            .filter(|_| app.items[idx] != TreeItem::AgentsDivider)
        {
            Some(matched) => render_found_row(
                slice,
                row as u16 + 1,
                width,
                app,
                &app.items[idx],
                matched,
                idx == app.cursor,
            ),
            None => render_tree_item(
                slice,
                row as u16 + 1,
                width,
                &app.items[idx],
                idx == app.cursor || app.in_visual(idx),
                app,
            ),
        }
        if idx == app.cursor {
            slice.set_terminal_cursor_position(0, row as u16 + 1);
        }
        let hit = match &app.items[idx] {
            TreeItem::Pane(key) => Some(Hit::Pane(key.clone())),
            TreeItem::Worktree(checkout) => Some(Hit::Worktree(checkout.clone())),
            TreeItem::Dormant(key) => Some(Hit::Dormant(key.clone())),
            TreeItem::Place(place) => Some(Hit::Place(place.clone())),
            TreeItem::SectionHeader(section, _) => Some(Hit::Section(*section)),
            _ => None,
        };
        if let Some(hit) = hit {
            app.hits
                .record_local(origin, Rect::new(0, row as u16 + 1, width, 1), hit);
        }
    }
}

fn render_tree_item(
    slice: &mut GridSlice<'_>,
    row: u16,
    width: u16,
    item: &TreeItem,
    selected: bool,
    app: &App,
) {
    match item {
        TreeItem::SectionHeader(section, count) => {
            let text = format!("─ {} ({count}) ", section.title());
            let fill = width.saturating_sub(display_width(&text) as u16);
            let style = if selected {
                Style::new().fg(Color::White).bg(Color::DarkGrey).bold()
            } else {
                Style::new().fg(Color::AnsiValue(242)).dim()
            };
            slice.fill_row(row, style);
            slice.put_str(
                0,
                row,
                &format!("{text}{}", "─".repeat(fill as usize)),
                style,
            );
        }
        TreeItem::SectionSpacer => {}
        TreeItem::AgentsDivider => {
            let text = "─ Agents ";
            let fill = width.saturating_sub(display_width(text) as u16);
            slice.put_str(
                0,
                row,
                &format!("{text}{}", "─".repeat(fill as usize)),
                Style::new().fg(Color::AnsiValue(242)).dim(),
            );
        }
        TreeItem::Workspace(key) => {
            if let Some(p) = app.panes.get(key) {
                render_header_row(
                    slice,
                    row,
                    width,
                    HeaderRow {
                        name: &p.short_path,
                        prefix: HostPrefix::of(app, p.host),
                        branch: &p.git_branch,
                        dirty: p.git_dirty,
                        style: if p.stashed {
                            Style::new().fg(Color::DarkGrey)
                        } else {
                            Style::new().fg(Color::White).bold()
                        },
                        branch_style: if p.stashed {
                            Style::new().fg(Color::AnsiValue(242))
                        } else {
                            Style::new().fg(Color::Green)
                        },
                    },
                );
            }
        }
        TreeItem::ProjectGroup(section, main) => {
            let Some((project, tree)) = app.main_checkout(main) else {
                return;
            };
            CheckoutRow {
                indent: "",
                status: Status::None,
                label: &project.short,
                label_style: Style::new().fg(Color::White).bold(),
                prefix: HostPrefix::of(app, main.host),
                muted: Section::is(*section, Kind::Stashed),
                tree: &tree,
                show_branch: true,
                running: app.running_in(main),
                selected,
            }
            .render(slice, row, width);
        }
        TreeItem::Pane(key) => {
            if let Some(p) = app.panes.get(key) {
                render_pane_row(slice, row, width, p, selected, app);
            }
        }
        TreeItem::ProjectHeader(main) => {
            if let Some(project) = app.projects.iter().find(|p| main.of_project(p)) {
                let prefix = HostPrefix::of(app, main.host);
                // In the name column of the checkout rows, after their status column.
                let avail = (width as usize).saturating_sub(4 + HostPrefix::width(prefix.as_ref()));
                let style = Style::new().fg(Color::White);
                let col = HostPrefix::put(prefix.as_ref(), slice, 3, row, style);
                slice.put_str(col, row, &truncate_width(&project.short, avail), style);
            }
        }
        TreeItem::Dormant(key) => render_dormant_row(slice, row, width, app, key, selected),
        TreeItem::Place(_) => {}
        TreeItem::Worktree(checkout) => {
            if let Some((project, tree)) = app.worktree(checkout) {
                let main = checkout.is_main();
                let agent = app.most_urgent_agent(checkout);
                let (indent, label) = if main {
                    ("", project.short.clone())
                } else {
                    ("  ", checkout_name(tree))
                };
                let session = app.has_session(checkout);
                CheckoutRow {
                    indent,
                    status: match agent {
                        Some(pane) => {
                            let (glyph, color) = status_glyph(pane, selected);
                            Status::Glyph(glyph, color)
                        }
                        None if session => Status::Glyph(SESSION_GLYPH, session_color(selected)),
                        None => Status::Blank,
                    },
                    label: &label,
                    label_style: Style::new().fg(if agent.is_some() || session {
                        Color::White
                    } else {
                        Color::AnsiValue(250)
                    }),
                    // A linked worktree's row names it under its project's row.
                    prefix: HostPrefix::of(app, checkout.host).filter(|_| main),
                    muted: false,
                    tree,
                    show_branch: main,
                    running: app.running_in(checkout),
                    selected,
                }
                .render(slice, row, width);
            }
        }
    }
}

/// Marks a checkout whose session runs without agents.
const SESSION_GLYPH: char = '>';

fn session_color(selected: bool) -> Color {
    if selected {
        Color::White
    } else {
        Color::AnsiValue(245)
    }
}

/// A finder row: its glyph, then its text with the matched characters in
/// yellow and the parent directories dim, and on the right what it is. A
/// long text loses its start, so the directory's own name stays.
fn render_found_row(
    slice: &mut GridSlice<'_>,
    row: u16,
    width: u16,
    app: &App,
    item: &TreeItem,
    highlights: &mut crate::finder::Highlights,
    selected: bool,
) {
    let base = if selected {
        Style::new().bg(Color::DarkGrey)
    } else {
        Style::new()
    };
    if selected {
        slice.fill_row(row, base);
    }
    let (glyph, glyph_color, detail) = match item {
        TreeItem::Pane(key) => match app.panes.get(key) {
            Some(pane) => {
                let (glyph, color) = status_glyph(pane, selected);
                (glyph, color, pane.provider.clone())
            }
            None => return,
        },
        TreeItem::Worktree(checkout) => {
            let detail = app
                .worktree(checkout)
                .map(|(_, tree)| {
                    let mut branch = tree.branch.clone();
                    if tree.dirty {
                        branch.push('*');
                    }
                    branch
                })
                .unwrap_or_default();
            match app.most_urgent_agent(checkout) {
                Some(pane) => {
                    let (glyph, color) = status_glyph(pane, selected);
                    (glyph, color, detail)
                }
                None if app.has_session(checkout) => {
                    (SESSION_GLYPH, session_color(selected), detail)
                }
                None => (' ', Color::Reset, detail),
            }
        }
        TreeItem::Dormant(_) => ('◌', Color::AnsiValue(245), "dormant".to_string()),
        TreeItem::Place(_) => (' ', Color::Reset, String::new()),
        _ => return,
    };
    let text = app.found_text(item);
    let matched = highlights.indices(&text);
    let quiet = matches!(item, TreeItem::Place(_) | TreeItem::Dormant(_));
    let name_style = base.fg(if selected {
        Color::White
    } else if quiet {
        Color::AnsiValue(250)
    } else {
        Color::White
    });
    let parent_style = base.fg(Color::AnsiValue(if selected { 250 } else { 244 }));
    let match_style = base.fg(Color::Yellow).bold();
    let detail_style = base.fg(Color::AnsiValue(242));
    // The directory's own name ends at the last `/` before the agent's window.
    let path_end = text.find("  ").unwrap_or(text.len());
    let name_start = text[..path_end].rfind('/').map_or(0, |at| at + 1);
    let mut cells: Vec<(char, Style)> = text
        .char_indices()
        .enumerate()
        .map(|(index, (at, c))| {
            let style = if matched.binary_search(&(index as u32)).is_ok() {
                match_style
            } else if at < name_start {
                parent_style
            } else if at >= path_end {
                detail_style
            } else {
                name_style
            };
            (c, style)
        })
        .collect();
    let cells_width = |cells: &[(char, Style)]| -> usize {
        cells
            .iter()
            .map(|(c, _)| display_width(c.encode_utf8(&mut [0; 4])))
            .sum()
    };
    // The detail goes first when the text does not fit beside it.
    let mut detail_width = display_width(&detail);
    let text_room = (width as usize).saturating_sub(4);
    if cells_width(&cells) + detail_width + 1 > text_room {
        detail_width = 0;
    }
    let avail = text_room.saturating_sub(detail_width + usize::from(detail_width > 0));
    if cells_width(&cells) > avail {
        while !cells.is_empty() && cells_width(&cells) + 1 > avail {
            cells.remove(0);
        }
        cells.insert(0, ('…', parent_style));
    }
    slice.set(1, row, glyph, base.fg(glyph_color));
    let mut col = 3;
    for (c, style) in cells {
        col = slice.put_str(col, row, c.encode_utf8(&mut [0; 4]), style);
    }
    if detail_width > 0 && (col as usize) + detail_width + 2 <= width as usize {
        let right = width.saturating_sub(detail_width as u16 + 1);
        slice.put_str(right, row, &detail, detail_style);
    }
}

/// A dormant workspace: a hollow glyph and its name, its host's tag, and on
/// the right its windows and the programs that come back (`↺`).
fn render_dormant_row(
    slice: &mut GridSlice<'_>,
    row: u16,
    width: u16,
    app: &App,
    key: &WorkspaceKey,
    selected: bool,
) {
    let Some(workspace) = app.dormant_workspace(key) else {
        return;
    };
    let (style, right_style) = if selected {
        let base = Style::new().bg(Color::DarkGrey);
        (base.fg(Color::White).bold(), base.fg(Color::AnsiValue(250)))
    } else {
        (
            Style::new().fg(Color::AnsiValue(250)),
            Style::new().fg(Color::AnsiValue(242)),
        )
    };
    if selected {
        slice.fill_row(row, style);
    }
    let right = if app.restoring.as_ref() == Some(key) {
        "restoring…".to_string()
    } else {
        let resumed = workspace
            .windows
            .iter()
            .flat_map(|window| &window.panes)
            .filter(|pane| pane.resume.is_some())
            .count();
        let windows = workspace.windows.len();
        let mut right = format!("{windows}w");
        if resumed > 0 {
            right.push_str(&format!(" {resumed}↺"));
        }
        right
    };
    let prefix = HostPrefix::of(app, key.host);
    let right_width = display_width(&right);
    let avail =
        (width as usize).saturating_sub(4 + right_width + HostPrefix::width(prefix.as_ref()));
    let mut col = slice.put_str(1, row, "◌ ", style.fg(Color::AnsiValue(245)));
    col = HostPrefix::put(prefix.as_ref(), slice, col, row, style);
    slice.put_str(col, row, &truncate_width(&workspace.name, avail), style);
    let right_col = width.saturating_sub(right_width as u16 + 1);
    slice.put_str(right_col, row, &right, right_style);
}

/// A checkout's branch, or the directory of a detached checkout.
fn checkout_name(tree: &CachedWorktree) -> String {
    if tree.branch == "detached" {
        let name = std::path::Path::new(&tree.path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        format!("{name} (detached)")
    } else {
        tree.branch.clone()
    }
}

/// The `<host>:` before the name of another host's project. The host's
/// name takes its color; the colon keeps the name's style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostPrefix {
    pub(super) host: String,
    /// The host's color, grey while it cannot be reached.
    pub(super) color: Color,
}

impl HostPrefix {
    /// The prefix of `host`'s project names; none for this machine.
    pub(super) fn of(app: &App, host: HostId) -> Option<Self> {
        let state = app.host(host);
        let color = state.color?;
        let color = if state.err.is_some() {
            Color::DarkGrey
        } else {
            color
        };
        Some(Self {
            host: state.host.name.clone(),
            color,
        })
    }

    pub(super) fn width(prefix: Option<&Self>) -> usize {
        prefix.map_or(0, |prefix| display_width(&prefix.host) + 1)
    }

    /// Writes `prefix` at `col` in the name's `style`, with the host's color,
    /// and returns the column after it.
    pub(super) fn put(
        prefix: Option<&Self>,
        slice: &mut GridSlice<'_>,
        col: u16,
        row: u16,
        style: Style,
    ) -> u16 {
        let Some(prefix) = prefix else {
            return col;
        };
        let col = slice.put_str(col, row, &prefix.host, style.fg(prefix.color));
        slice.put_str(col, row, ":", style)
    }
}

/// One checkout: after `indent`, an optional status column and its label on
/// the left; branch, `*` for changes and the distance to upstream on the
/// right. A muted row is grey; a running action also greys the row and
/// replaces the right side with its description.
struct CheckoutRow<'a> {
    indent: &'a str,
    pub(super) status: Status,
    pub(super) label: &'a str,
    label_style: Style,
    pub(super) prefix: Option<HostPrefix>,
    muted: bool,
    pub(super) tree: &'a CachedWorktree,
    show_branch: bool,
    pub(super) running: Option<&'a Running>,
    pub(super) selected: bool,
}

/// The status column of a checkout row.
#[derive(Clone, Copy)]
enum Status {
    /// The row has no status column.
    None,
    /// The column is empty: no agents work there.
    Blank,
    /// The glyph of the checkout's most urgent agent.
    Glyph(char, Color),
}

impl CheckoutRow<'_> {
    pub(super) fn render(self, slice: &mut GridSlice<'_>, row: u16, width: u16) {
        let tree = self.tree;
        let grey = self.muted || self.running.is_some();
        let (mut style, mut right_style) = if grey {
            (
                Style::new().fg(Color::AnsiValue(245)),
                Style::new().fg(Color::AnsiValue(242)),
            )
        } else {
            (self.label_style, Style::new().fg(Color::Green))
        };
        if self.selected {
            if grey {
                style = style.fg(Color::Grey);
                right_style = right_style.fg(Color::Grey);
            }
            style = style.bg(Color::DarkGrey).bold();
            right_style = right_style.bg(Color::DarkGrey);
        }
        let right = match self.running {
            Some(running) => format!("{}…", running.description),
            None => {
                let mut branch = if self.show_branch {
                    tree.branch.clone()
                } else {
                    String::new()
                };
                if tree.dirty {
                    branch.push('*');
                }
                let badge = distance_badge(tree);
                [branch, badge].join(if tree.ahead + tree.behind > 0 {
                    " "
                } else {
                    ""
                })
            }
        };
        let status_w = match self.status {
            Status::None => 0,
            Status::Blank | Status::Glyph(..) => 2,
        };
        let prefix = self.prefix.as_ref();
        let name_avail = (width as usize).saturating_sub(
            display_width(&right)
                + 3
                + display_width(self.indent)
                + status_w
                + HostPrefix::width(prefix),
        );
        let name = truncate_width(self.label, name_avail.max(1));
        slice.fill_row(row, style);
        let mut col = slice.put_str(0, row, " ", style);
        col = slice.put_str(col, row, self.indent, style);
        match self.status {
            Status::None => {}
            Status::Blank => col = slice.put_str(col, row, "  ", style),
            Status::Glyph(glyph, color) => {
                slice.set(col, row, glyph, style.fg(color));
                col = slice.put_str(col + 1, row, " ", style);
            }
        }
        // A grey row keeps a dim shade of its host's color.
        let prefix_style = if grey { style.dim() } else { style };
        col = HostPrefix::put(prefix, slice, col, row, prefix_style);
        col = slice.put_str(col, row, &name, style);
        let pad = width
            .saturating_sub(col)
            .saturating_sub(display_width(&right) as u16)
            .saturating_sub(1);
        if display_width(&right) < width as usize {
            col = slice.put_padded(col, row, pad, "", style);
            slice.put_str(col, row, &right, right_style);
        }
    }
}

fn distance_badge(tree: &CachedWorktree) -> String {
    let mut badge = String::new();
    if tree.ahead > 0 {
        badge.push_str(&format!("↑{}", tree.ahead));
    }
    if tree.behind > 0 {
        badge.push_str(&format!("↓{}", tree.behind));
    }
    badge
}

struct HeaderRow<'a> {
    pub(super) name: &'a str,
    pub(super) prefix: Option<HostPrefix>,
    pub(super) branch: &'a str,
    pub(super) dirty: bool,
    pub(super) style: Style,
    branch_style: Style,
}

fn render_header_row(slice: &mut GridSlice<'_>, row: u16, width: u16, header: HeaderRow<'_>) {
    let HeaderRow {
        name,
        prefix,
        branch,
        dirty,
        style,
        branch_style,
    } = header;
    let avail = (width as usize).saturating_sub(2 + HostPrefix::width(prefix.as_ref()));
    let mut branch = branch.to_string();
    if !branch.is_empty() && dirty {
        branch.push('*');
    }
    let mut name = name.to_string();
    if !branch.is_empty() {
        let needed = display_width(&name) + 1 + display_width(&branch);
        if needed > avail {
            let branch_avail = avail.saturating_sub(display_width(&name) + 1);
            if branch_avail >= 4 {
                branch = truncate_width(&branch, branch_avail);
            } else {
                branch.clear();
            }
        }
    }
    if branch.is_empty() {
        name = truncate_width(&name, avail);
    }
    let mut col = slice.put_str(0, row, " ", style);
    col = HostPrefix::put(prefix.as_ref(), slice, col, row, style);
    col = slice.put_str(col, row, &name, style);
    if !branch.is_empty() {
        let pad = width
            .saturating_sub(col)
            .saturating_sub(display_width(&branch) as u16)
            .saturating_sub(1);
        col = slice.put_padded(col, row, pad, "", style);
        col = slice.put_str(col, row, &branch, branch_style);
        let _ = slice.put_str(col, row, " ", branch_style);
    } else {
        slice.put_padded(col, row, width.saturating_sub(col), "", style);
    }
}

/// An agent's status: `●` busy (orange) or unread (violet), `○` waiting
/// (orange) or idle, `✓` completed. An idle agent whose background
/// processes still run is orange, with `◌` for its ring. Stashed agents are
/// grey.
pub(super) fn status_glyph(p: &Pane, selected: bool) -> (char, Color) {
    const RUNNING: Color = Color::Rgb {
        r: 217,
        g: 119,
        b: 6,
    };
    let color = if p.stashed && !selected {
        Color::AnsiValue(242)
    } else {
        match p.status {
            PaneStatus::Busy | PaneStatus::Waiting => RUNNING,
            PaneStatus::Idle if p.background => RUNNING,
            PaneStatus::Unread => Color::Rgb {
                r: 155,
                g: 155,
                b: 245,
            },
            PaneStatus::Idle if selected => Color::White,
            PaneStatus::Idle => Color::DarkGrey,
        }
    };
    let glyph = if p.completed {
        '✓'
    } else {
        match p.status {
            PaneStatus::Idle if p.background => '◌',
            PaneStatus::Idle | PaneStatus::Waiting => '○',
            PaneStatus::Busy | PaneStatus::Unread => '●',
        }
    };
    (glyph, color)
}

/// How much an agent needs you, most first: unread news, work in progress,
/// then nothing. Stashed agents come after all others.
pub(super) fn urgency(p: &Pane) -> (bool, u8) {
    let rank = match p.status {
        PaneStatus::Unread => 0,
        PaneStatus::Busy | PaneStatus::Waiting => 1,
        PaneStatus::Idle => 2,
    };
    (p.stashed, rank)
}

const WORKTREE_GLYPH: char = '⎇';
/// The busy orange, dimmed.
pub(super) const WORKTREE_COLOR: Color = Color::Rgb {
    r: 170,
    g: 100,
    b: 30,
};

pub(super) fn render_pane_row(
    slice: &mut GridSlice<'_>,
    row: u16,
    width: u16,
    p: &Pane,
    selected: bool,
    app: &App,
) {
    const PREFIX: &str = "   ";
    const ELAPSED_SLOT_W: usize = 5;

    let selected_style = Style::new().fg(Color::White).bg(Color::DarkGrey).bold();
    let stashed_style = Style::new().fg(Color::AnsiValue(245));
    let normal_dim = Style::new().fg(Color::DarkGrey);
    let fill_style = if selected {
        selected_style
    } else if p.stashed {
        stashed_style
    } else {
        Style::default()
    };
    slice.fill_row(row, fill_style);

    let mut win_label = pane_label(p);
    // Where the agent runs: its linked worktree, marked with a branch glyph and
    // tinted, or else its session's slug.
    let in_worktree = !p.short_path.is_empty() && p.path != p.project_root;
    let mut place = if in_worktree {
        format!("{WORKTREE_GLYPH} {}", p.short_path)
    } else {
        p.slug.clone()
    };

    let mut elapsed = String::new();
    if p.status != PaneStatus::Busy {
        elapsed = elapsed_label(p);
        if !elapsed.is_empty() {
            elapsed = format!(" {elapsed} ");
            if display_width(&elapsed) > ELAPSED_SLOT_W {
                elapsed = truncate_width(&elapsed, ELAPSED_SLOT_W);
            }
            let pad = ELAPSED_SLOT_W.saturating_sub(display_width(&elapsed));
            elapsed = format!("{}{elapsed}", " ".repeat(pad));
        }
    }
    if elapsed.is_empty() {
        elapsed = " ".repeat(ELAPSED_SLOT_W);
    }

    let prefix_w = display_width(PREFIX);
    let middle_avail = (width as usize)
        .saturating_sub(prefix_w)
        .saturating_sub(2)
        .saturating_sub(ELAPSED_SLOT_W);
    if display_width(&win_label) > middle_avail {
        win_label = truncate_width(&win_label, middle_avail);
    }
    let remaining = middle_avail.saturating_sub(display_width(&win_label));

    let mut sep_w = 2usize;
    if let Some(target_w) = app.project_win_width.get(&(p.host, p.project_root.clone()))
        && *target_w > display_width(&win_label)
    {
        let aligned = 2 + *target_w - display_width(&win_label);
        if remaining >= aligned + 2 {
            sep_w = aligned;
        }
    }

    if place.is_empty() || remaining < sep_w + 2 {
        place.clear();
    } else if display_width(&place) > remaining - sep_w {
        place = truncate_width(&place, remaining - sep_w);
    }
    let place_w = if place.is_empty() {
        0
    } else {
        sep_w + display_width(&place)
    };
    let gap = remaining.saturating_sub(place_w);

    let (icon, icon_color) = status_glyph(p, selected);

    let text_style = if selected {
        selected_style
    } else if p.stashed {
        stashed_style
    } else {
        provider_style(&p.provider)
    };
    let dim_style = if selected {
        selected_style
    } else if p.stashed {
        Style::new().fg(Color::AnsiValue(242))
    } else {
        normal_dim
    };

    let mut col = 0;
    col = slice.put_str(
        col,
        row,
        PREFIX,
        if selected { selected_style } else { dim_style },
    );
    slice.set(col, row, icon, fill_style.fg(icon_color));
    col += 1;
    col = slice.put_str(col, row, " ", fill_style);
    col = slice.put_str(col, row, &win_label, text_style);
    if !place.is_empty() {
        col = slice.put_str(col, row, &" ".repeat(sep_w), dim_style);
        let place_style = if !in_worktree {
            dim_style.italic()
        } else if !selected {
            Style::new().fg(WORKTREE_COLOR)
        } else {
            dim_style
        };
        col = slice.put_str(col, row, &place, place_style);
    }
    col = slice.put_str(col, row, &" ".repeat(gap), dim_style);
    let _ = slice.put_str(col, row, &elapsed, dim_style);
}

pub(super) fn pane_label(p: &Pane) -> String {
    let mut label = if p.window_name.is_empty() {
        format!("{}:{}", p.session, p.window)
    } else {
        format!("{}:{}", p.window, p.window_name)
    };
    if !p.pane.is_empty() {
        label.push('.');
        label.push_str(&p.pane);
    }
    label
}

pub(super) fn provider_style(provider: &str) -> Style {
    let color = Provider::find(provider).map_or(Color::DarkGrey, |provider| {
        let (r, g, b) = provider.color;
        Color::Rgb { r, g, b }
    });
    Style::new().fg(color)
}

pub(super) fn elapsed_label(p: &Pane) -> String {
    if p.status == PaneStatus::Busy {
        return String::new();
    }
    let Some(t) = p.last_active else {
        return String::new();
    };
    short_duration((chrono::Utc::now() - t).num_seconds())
}

/// `secs` in its largest whole unit, such as `5m` or `3d`.
pub(super) fn short_duration(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

pub(super) fn display_width(s: &str) -> usize {
    usize::from(smelt_term::display_width(s))
}

pub(super) fn truncate_width(s: &str, max: usize) -> String {
    if display_width(s) <= max {
        return s.to_string();
    }
    let limit = u16::try_from(max.saturating_sub(1)).unwrap_or(u16::MAX);
    let mut out = smelt_term::truncate_width(s, limit);
    if max >= 1 {
        out.push('…');
    }
    out
}
