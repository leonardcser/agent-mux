//! Drawing the preview: the selected agent's screen, or the summary of the
//! selected checkout, workspace or directory, and the help.

use std::time::Instant;

use crossterm::event::KeyCode;

use smelt_term::geometry::Rect;
use smelt_term::grid::{Color, GridSlice, Style};

use agent_mux_config::View;
use agent_mux_core::host::HostId;
use agent_mux_core::pane::Pane;
use agent_mux_core::paths::shorten_home;
use agent_mux_core::state::{CachedProject, CachedWorktree};
use agent_mux_core::workspace::Workspace;

use super::commands::works_in_the_finder;
use super::model::{CheckoutKey, Hit, PlaceKey, TreeItem, target_checkout};
use super::sidebar::{
    HostPrefix, display_width, elapsed_label, pane_label, short_duration, status_glyph,
    truncate_width,
};
use super::{App, Confirmation, LOADING_DELAY};
use crate::actions;
use crate::keymap::{Command, Stroke};
use crate::summary::{self, Summary};

/// The preview, with the keys that can follow a pending sequence over its
/// bottom.
pub(super) fn render_preview(slice: &mut GridSlice<'_>, app: &mut App) {
    render_preview_content(slice, app);
    render_pending_keys(slice, app);
}

/// The keys that complete the pending sequence, under a rule titled with
/// the keys pressed so far, at the bottom of the preview.
fn render_pending_keys(slice: &mut GridSlice<'_>, app: &App) {
    if app.pending.is_empty() {
        return;
    }
    let next = app.keymap.continuations(&app.pending, app.keys_view());
    let width = slice.width();
    let height = usize::from(slice.height());
    if next.is_empty() || height < 2 {
        return;
    }
    let shown = next.len().min(height - 1);
    let top = (height - shown - 1) as u16;
    let rule = Style::new().fg(Color::AnsiValue(239));
    let key = Style::new().fg(Color::Yellow).bold();
    let dim = Style::new().fg(Color::DarkGrey);
    let blank = " ".repeat(usize::from(width));
    for row in top..slice.height() {
        slice.put_str(0, row, &blank, Style::new());
    }
    let pressed: String = app.pending.iter().map(Stroke::to_string).collect();
    slice.put_str(0, top, &"─".repeat(usize::from(width)), rule);
    let col = slice.put_str(1, top, " ", rule);
    let col = slice.put_str(col, top, &pressed, key);
    slice.put_str(col, top, "… ", rule);
    let label_width = next
        .iter()
        .map(|(label, _)| display_width(label))
        .max()
        .unwrap_or(0);
    for (row, (label, text)) in (top + 1..).zip(next.iter().take(shown)) {
        slice.put_str(2, row, label, key);
        slice.put_str(4 + label_width as u16, row, text, dim);
    }
}

fn render_preview_content(slice: &mut GridSlice<'_>, app: &mut App) {
    if let Some(confirmation) = &app.confirmation {
        render_confirmation(slice, app, confirmation);
        return;
    }
    if app.show_help {
        render_help(slice, app);
        return;
    }
    if let Some(workspace) = app
        .current_dormant()
        .and_then(|key| app.dormant_workspace(&key))
    {
        render_dormant(slice, workspace);
        return;
    }
    if let Some(TreeItem::Place(place)) = app.items.get(app.cursor) {
        render_place(slice, app, place);
        return;
    }
    if let Some((project, tree)) = app.current_worktree() {
        let origin = slice.grid_rect();
        for (rect, hit) in render_checkout(slice, app, project, tree) {
            app.hits.record_local(origin, rect, hit);
        }
        return;
    }
    if app.current_pane().is_none() {
        render_empty_preview(slice, app);
        return;
    }
    let lines = app
        .current_pane()
        .and_then(|pane| app.previews.get(&pane.key()))
        .map(|capture| &capture.lines)
        .filter(|lines| !lines.is_empty());
    let Some(lines) = lines else {
        let key = app.current_pane().map(Pane::key);
        let since = match (&app.preview_missing, key) {
            (Some((missing, since)), Some(key)) if *missing == key => *since,
            (_, key) => {
                let now = Instant::now();
                app.preview_missing = key.map(|key| (key, now));
                now
            }
        };
        if since.elapsed() >= LOADING_DELAY {
            slice.put_str(1, 1, "loading preview…", Style::new().fg(Color::DarkGrey));
        }
        return;
    };
    // The pane's last row is on the preview's last row, as each pane's
    // screen ends above the status line.
    let height = usize::from(slice.height());
    let shown = &lines[lines.len().saturating_sub(height)..];
    for (row, line) in (height - shown.len()..).zip(shown) {
        slice.put_line(0, row as u16, line);
    }
}

/// Asks to confirm what waits for it, listing what it may lose: uncommitted
/// changes, unpushed commits, and the agents it stops.
fn render_confirmation(slice: &mut GridSlice<'_>, app: &App, confirmation: &Confirmation) {
    let dim = Style::new().fg(Color::DarkGrey);
    let key = Style::new().fg(Color::Yellow).bold();
    let title = Style::new().fg(Color::White).bold();
    let mut row = match confirmation {
        Confirmation::Action(action, target) => {
            slice.put_str(2, 1, &format!("{}?", action.description), title);
            slice.put_str(2, 2, &target.path, dim);
            if !target.branch.is_empty() {
                slice.put_str(
                    2,
                    3,
                    &format!("branch {}", target.branch),
                    Style::new().fg(Color::Green),
                );
            }
            let row = put_losses(slice, app, target, action.stop_agents, 2, 5);
            if action.stop_agents {
                let mut agents: Vec<_> = app.checkout_agents(&target_checkout(target)).collect();
                agents.sort_by_key(|pane| pane.order);
                put_agents(slice, &agents, 4, row)
            } else {
                row
            }
        }
        Confirmation::Kill(keys) => {
            slice.put_str(2, 1, &format!("kill {} agents?", keys.len()), title);
            let agents: Vec<_> = keys.iter().filter_map(|key| app.panes.get(key)).collect();
            put_agents(slice, &agents, 4, 3)
        }
        Confirmation::Remove {
            worktrees,
            projects,
        } => {
            let question = match worktrees.len() {
                1 => "delete worktree?".to_string(),
                count => format!("delete {count} worktrees?"),
            };
            slice.put_str(2, 1, &question, title);
            let mut row = 3;
            for target in worktrees {
                slice.put_str(2, row, &target.path, Style::new().fg(Color::White));
                row += 1;
                if !target.branch.is_empty() {
                    let branch = format!("branch {}", target.branch);
                    slice.put_str(4, row, &branch, Style::new().fg(Color::Green));
                    row += 1;
                }
                row = put_losses(slice, app, target, true, 4, row);
                let mut agents: Vec<_> = app.checkout_agents(&target_checkout(target)).collect();
                agents.sort_by_key(|pane| pane.order);
                row = put_agents(slice, &agents, 6, row);
            }
            if !projects.is_empty() {
                let count = projects.len();
                let noun = if count == 1 { "project" } else { "projects" };
                row += 1;
                slice.put_str(2, row, &format!("and forget {count} {noun}"), dim);
                row += 1;
            }
            row
        }
    };
    row += 1;
    slice.put_str(2, row, "y", key);
    slice.put_str(12, row, "confirm", dim);
    slice.put_str(2, row + 1, "n/esc", key);
    slice.put_str(12, row + 1, "cancel", dim);
}

/// Puts at `row` what changing `target` loses, and returns the next row.
fn put_losses(
    slice: &mut GridSlice<'_>,
    app: &App,
    target: &actions::Target,
    stops_agents: bool,
    col: u16,
    mut row: u16,
) -> u16 {
    let warning = Style::new().fg(Color::Red);
    let checkout = target_checkout(target);
    let tree = app.worktree(&checkout).map(|(_, tree)| tree);
    if tree.is_some_and(|tree| tree.dirty) {
        slice.put_str(col, row, "! uncommitted changes", warning);
        row += 1;
    }
    if let Some(ahead) = tree.map(|tree| tree.ahead).filter(|ahead| *ahead > 0) {
        slice.put_str(col, row, &format!("! {ahead} commits not pushed"), warning);
        row += 1;
    }
    let agents = if stops_agents {
        app.checkout_agents(&checkout).count()
    } else {
        0
    };
    if agents > 0 {
        let noun = if agents == 1 { "agent" } else { "agents" };
        slice.put_str(col, row, &format!("! stops {agents} {noun}"), warning);
        row += 1;
    }
    row
}

/// Lists `agents` from `row` at `col`, and returns the next row.
fn put_agents(slice: &mut GridSlice<'_>, agents: &[&Pane], col: u16, mut row: u16) -> u16 {
    for pane in agents {
        slice.put_str(
            col,
            row,
            &pane_label(pane),
            Style::new().fg(Color::DarkGrey),
        );
        row += 1;
    }
    row
}

pub(super) fn render_empty_preview(slice: &mut GridSlice<'_>, app: &App) {
    if app.panes.is_empty()
        && let Some(since) = app.loading_since
    {
        if since.elapsed() >= LOADING_DELAY {
            slice.put_str(
                2,
                1,
                "Loading sessions...",
                Style::new().fg(Color::DarkGrey),
            );
        }
        return;
    }
    let (title, detail) = match app.view {
        View::Projects => (
            "No known projects",
            "Projects appear while a session or agent runs in them. / finds any directory.",
        ),
        View::Agents if app.panes.is_empty() => (
            "No active agents",
            "Press Tab to browse projects and checkouts.",
        ),
        View::Agents => (
            "Select an agent",
            "Move into a section or press Enter to expand it.",
        ),
    };
    slice.put_str(2, 1, title, Style::new().fg(Color::White).bold());
    slice.put_str(2, 3, detail, Style::new().fg(Color::DarkGrey));
}

fn render_help(slice: &mut GridSlice<'_>, app: &App) {
    let title = Style::new().fg(Color::White).bold();
    let key = Style::new().fg(Color::Yellow).bold();
    let dim = Style::new().fg(Color::DarkGrey);
    slice.put_str(2, 1, "Keybindings", title);
    let view = app.keys_view();
    let finder = app.finder.is_some();
    // In the finder, Tab and Esc go back to typing.
    let typing = [Stroke::key(KeyCode::Tab), Stroke::key(KeyCode::Esc)];
    let mut rows = app.keymap.builtin_help(view, |binding| {
        !finder
            || !typing.iter().any(|key| binding.keys == [*key])
                && !matches!(binding.command, Command::Builtin(builtin) if !works_in_the_finder(builtin))
    });
    if finder {
        rows.insert(0, ("<tab>/<esc>".to_string(), "type the query again"));
    }
    rows.push(("[n]".to_string(), "repeat a move or resize n times"));
    rows.push(("drag".to_string(), "resize sidebar"));
    let builtin_rows = rows.len();
    let actions = app
        .keymap
        .bindings(view)
        .filter_map(|binding| match &binding.command {
            Command::Action(action) => Some((binding.label(), action.description.as_str())),
            Command::Builtin(_) => None,
        });
    let rows: Vec<_> = rows.into_iter().chain(actions).collect();
    let label_width = rows
        .iter()
        .map(|(label, _)| display_width(label))
        .max()
        .unwrap_or(0);
    for (i, (label, help)) in rows.iter().enumerate() {
        // Action rows follow the built-in ones after a blank row.
        let y = i as u16 + 3 + u16::from(i >= builtin_rows);
        slice.put_str(2, y, label, key);
        slice.put_str(4 + label_width as u16, y, help, dim);
    }
}

/// A directory without a session: where it is, and the keys that act on it.
fn render_place(slice: &mut GridSlice<'_>, app: &App, place: &PlaceKey) {
    let dim = Style::new().fg(Color::DarkGrey);
    let key = Style::new().fg(Color::Yellow).bold();
    let name = std::path::Path::new(&place.path).file_name().map_or_else(
        || place.path.clone(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut col = 2;
    if place.host != HostId::LOCAL {
        col = HostPrefix::put(
            HostPrefix::of(app, place.host).as_ref(),
            slice,
            col,
            1,
            heading_style(),
        );
    }
    slice.put_str(col, 1, &name, heading_style());
    slice.put_str(2, 2, &shorten_home(&place.path), dim);
    let opening = app.opening.as_ref() == Some(place);
    let mut col = slice.put_str(2, 4, "Enter", key);
    col = slice.put_str(
        col,
        4,
        if opening {
            " opening…"
        } else {
            " open a session here   "
        },
        dim,
    );
    if !opening {
        col = slice.put_str(col, 4, "C-y", key);
        slice.put_str(col, 4, " copy path", dim);
    }
}

/// What restoring a dormant workspace brings back: each window, and in it
/// each pane's directory and the command it runs again.
fn render_dormant(slice: &mut GridSlice<'_>, workspace: &Workspace) {
    let dim = Style::new().fg(Color::DarkGrey);
    let key = Style::new().fg(Color::Yellow).bold();
    let mut col = slice.put_str(2, 1, &workspace.name, heading_style());
    col = slice.put_str(col, 1, "  dormant", dim);
    if workspace.used > 0 {
        let since = chrono::Utc::now().timestamp() - workspace.used as i64;
        slice.put_str(
            col,
            1,
            &format!(", used {} ago", short_duration(since)),
            dim,
        );
    }
    slice.put_str(2, 2, &shorten_home(&workspace.path), dim);
    let mut col = slice.put_str(2, 3, "Enter", key);
    col = slice.put_str(col, 3, " restore   ", dim);
    col = slice.put_str(col, 3, "dd", key);
    slice.put_str(col, 3, " forget", dim);
    let blocks: Vec<Block> = workspace
        .windows
        .iter()
        .map(|window| {
            let name = window
                .name
                .clone()
                .or_else(|| window.panes.first().map(|pane| pane.program.clone()))
                .unwrap_or_default();
            let mut heading = vec![(format!("{}: {name}", window.index), heading_style())];
            if window.active {
                heading.push(("  active".to_string(), dim));
            }
            let rows = window
                .panes
                .iter()
                .map(|pane| {
                    let path = shorten_home(&pane.path);
                    let command = pane.resume.as_deref().unwrap_or("shell");
                    Row {
                        spans: vec![
                            (command.to_string(), Style::new().fg(Color::AnsiValue(250))),
                            ("  ".to_string(), Style::new()),
                            (path, dim),
                        ],
                        note: None,
                        hit: None,
                    }
                })
                .collect();
            Block { heading, rows }
        })
        .collect();
    render_blocks(slice, 5, &blocks);
}

/// The selected checkout's Git state.
fn checkout_state(tree: &CachedWorktree) -> String {
    let mut state = vec![if tree.branch.is_empty() {
        "Not a Git repository".to_string()
    } else {
        format!("branch {}", tree.branch)
    }];
    if tree.dirty {
        state.push("uncommitted changes".to_string());
    }
    if tree.ahead > 0 {
        state.push(format!("{} to push", tree.ahead));
    }
    if tree.behind > 0 {
        state.push(format!("{} to pull", tree.behind));
    }
    state.join("  ")
}

/// A titled list in a checkout's preview.
struct Block {
    pub(super) heading: Vec<(String, Style)>,
    pub(super) rows: Vec<Row>,
}

/// One line of a block: text on the left, an optional note on the right.
struct Row {
    pub(super) spans: Vec<(String, Style)>,
    note: Option<(String, Style)>,
    pub(super) hit: Option<Hit>,
}

impl Row {
    pub(super) fn text(text: impl Into<String>, style: Style) -> Self {
        Self {
            spans: vec![(text.into(), style)],
            note: None,
            hit: None,
        }
    }
}

/// The selected checkout and its Git state, then its agents, uncommitted
/// changes and commits, which share the rows left. Returns where each agent
/// row is, to click.
fn render_checkout(
    slice: &mut GridSlice<'_>,
    app: &App,
    project: &CachedProject,
    tree: &CachedWorktree,
) -> Vec<(Rect, Hit)> {
    let dim = Style::new().fg(Color::DarkGrey);
    let name = Style::new().fg(Color::White).bold();
    let prefix = HostPrefix::of(app, project.host);
    let mut col = HostPrefix::put(prefix.as_ref(), slice, 2, 1, name);
    col = slice.put_str(col, 1, &project.short, name);
    col = slice.put_str(col, 1, "  ", dim);
    slice.put_str(col, 1, &checkout_state(tree), Style::new().fg(Color::Green));
    slice.put_str(2, 2, &tree.path, dim);
    let mut top = 4;
    let checkout = CheckoutKey::new(project.host, &project.root, &tree.path);
    if let Some(running) = app.running_in(&checkout) {
        slice.put_str(2, 3, &format!("{}…", running.description), dim);
        top += 1;
    }

    let mut blocks = Vec::new();
    let agents = app.checkout_rows(&checkout);
    if !agents.is_empty() {
        blocks.push(agents_block(&agents));
    }
    if !tree.branch.is_empty() {
        match app.summaries.get(&(project.host, tree.path.clone())) {
            Some(summary) => {
                blocks.push(changes_block(summary));
                let base = app.summary_request().and_then(|request| request.base);
                blocks.push(commits_block(summary, base.as_deref()));
            }
            None => blocks.push(Block {
                heading: vec![("Changes".to_string(), heading_style())],
                rows: vec![Row::text("loading…", dim)],
            }),
        }
    }
    render_blocks(slice, top, &blocks)
}

fn heading_style() -> Style {
    Style::new().fg(Color::White).bold()
}

fn agents_block(agents: &[&Pane]) -> Block {
    let rows = agents
        .iter()
        .map(|pane| {
            let (glyph, color) = status_glyph(pane, false);
            let mut spans = vec![
                (glyph.to_string(), Style::new().fg(color)),
                (" ".to_string(), Style::new()),
                (pane_label(pane), Style::new().fg(Color::AnsiValue(250))),
            ];
            if pane.stashed {
                spans.push(("  stashed".to_string(), Style::new().fg(Color::DarkGrey)));
            }
            Row {
                spans,
                note: Some((elapsed_label(pane), Style::new().fg(Color::DarkGrey))),
                hit: Some(Hit::Agent(pane.key())),
            }
        })
        .collect();
    Block {
        heading: vec![("Agents".to_string(), heading_style())],
        rows,
    }
}

/// `3 files  +40 −2`, as spans after a heading.
fn stat_spans(stat: Option<summary::Stat>) -> Vec<(String, Style)> {
    let Some(stat) = stat.filter(|stat| stat.files > 0) else {
        return Vec::new();
    };
    let noun = if stat.files == 1 { "file" } else { "files" };
    vec![
        (
            format!("  {} {noun}  ", stat.files),
            Style::new().fg(Color::DarkGrey),
        ),
        (
            format!("+{}", stat.insertions),
            Style::new().fg(Color::Green),
        ),
        (format!(" −{}", stat.deletions), Style::new().fg(Color::Red)),
    ]
}

fn changes_block(summary: &Summary) -> Block {
    let dim = Style::new().fg(Color::DarkGrey);
    let mut heading = vec![("Changes".to_string(), heading_style())];
    if summary.changes.is_empty() {
        heading.push(("  none".to_string(), dim));
    }
    heading.extend(stat_spans(summary.change_stat));
    let rows = summary
        .changes
        .iter()
        .map(|change| {
            // Like `git status --short`: staged in green, the rest in red.
            let (staged, unstaged) = change.code.split_at(1);
            let (staged_color, unstaged_color) = if change.code == "??" {
                (Color::Red, Color::Red)
            } else {
                (Color::Green, Color::Red)
            };
            Row {
                spans: vec![
                    (staged.to_string(), Style::new().fg(staged_color)),
                    (unstaged.to_string(), Style::new().fg(unstaged_color)),
                    (" ".to_string(), Style::new()),
                    (change.path.clone(), Style::new().fg(Color::AnsiValue(250))),
                ],
                note: None,
                hit: None,
            }
        })
        .collect();
    Block { heading, rows }
}

/// A linked worktree's commits since `base`, or the main checkout's recent
/// commits with the ones not pushed marked.
fn commits_block(summary: &Summary, base: Option<&str>) -> Block {
    let dim = Style::new().fg(Color::DarkGrey);
    let push = Style::new().fg(Color::Yellow);
    let mut heading = Vec::new();
    match base {
        Some(base) => {
            heading.push((format!("Since {base}"), heading_style()));
            let count = summary.commit_count;
            let text = match count {
                0 => "  no commits".to_string(),
                1 => "  1 commit".to_string(),
                _ => format!("  {count} commits"),
            };
            heading.push((text, dim));
            heading.extend(stat_spans(summary.commit_stat));
        }
        None => {
            heading.push(("Commits".to_string(), heading_style()));
            if summary.commit_count > 0 {
                heading.push((format!("  ↑{} not pushed", summary.commit_count), push));
            }
        }
    }
    let marks = base.is_none() && summary.commit_count > 0;
    let rows = summary
        .commits
        .iter()
        .map(|commit| {
            let mut spans = Vec::new();
            if marks {
                let mark = if commit.unpushed { "↑ " } else { "  " };
                spans.push((mark.to_string(), push));
            }
            spans.push((commit.hash.clone(), Style::new().fg(Color::Yellow)));
            spans.push((" ".to_string(), Style::new()));
            spans.push((
                commit.subject.clone(),
                Style::new().fg(Color::AnsiValue(250)),
            ));
            Row {
                spans,
                note: Some((commit.age.clone(), dim)),
                hit: None,
            }
        })
        .collect();
    Block { heading, rows }
}

/// Draws `blocks` from row `top` down, a blank row between them. Each block
/// gets a share of the rows left for its own rows; one that does not fit
/// ends with how many rows it hides. Returns the hits of the drawn rows.
fn render_blocks(slice: &mut GridSlice<'_>, top: u16, blocks: &[Block]) -> Vec<(Rect, Hit)> {
    let width = slice.width();
    let height = usize::from(slice.height());
    let chrome = blocks.len() * 2 - usize::from(!blocks.is_empty());
    let rows = height.saturating_sub(usize::from(top) + chrome);
    let wanted: Vec<usize> = blocks.iter().map(|block| block.rows.len()).collect();
    let given = summary::share(&wanted, rows);
    let dim = Style::new().fg(Color::DarkGrey);
    let mut hits = Vec::new();
    let mut y = top;
    for (block, given) in blocks.iter().zip(given) {
        if usize::from(y) >= height {
            break;
        }
        put_spans(slice, y, &block.heading, None);
        y += 1;
        let hidden = block.rows.len() - given;
        let shown = if hidden > 0 {
            given.saturating_sub(1)
        } else {
            given
        };
        for row in &block.rows[..shown] {
            put_spans(slice, y, &row.spans, row.note.as_ref());
            if let Some(hit) = &row.hit {
                hits.push((Rect::new(0, y, width, 1), hit.clone()));
            }
            y += 1;
        }
        if hidden > 0 && given > 0 {
            let more = block.rows.len() - shown;
            slice.put_str(2, y, &format!("+{more} more"), dim);
            y += 1;
        }
        y += 1;
    }
    hits
}

/// One line from column 2: `spans` cut to leave room for `note`, which is
/// right-aligned.
fn put_spans(
    slice: &mut GridSlice<'_>,
    y: u16,
    spans: &[(String, Style)],
    note: Option<&(String, Style)>,
) {
    let width = usize::from(slice.width());
    let note_width = note.map_or(0, |(text, _)| display_width(text) + 2);
    let mut room = width.saturating_sub(2 + 2 + note_width);
    let mut col = 2u16;
    for (text, style) in spans {
        if room == 0 {
            break;
        }
        let text = truncate_width(text, room);
        room -= display_width(&text);
        col = slice.put_str(col, y, &text, *style);
    }
    if let Some((text, style)) = note {
        let x = width.saturating_sub(display_width(text) + 2);
        slice.put_str(x as u16, y, text, *style);
    }
}
