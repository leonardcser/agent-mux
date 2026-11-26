use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use smelt_term::ansi::parse_ansi_lines;
use smelt_term::geometry::Rect;
use smelt_term::grid::{Color, GridSlice, Style};
use smelt_term::{
    Axis, DividerStyles, HitRegistry, LayoutTree, Line, NoopSizer, PaintId, ResolvedLayout, Split,
    SplitOptions, SplitPane, SplitResizeMode, SplitResponse, SplitSize, Surface, TerminalSession,
};

use crate::actions::{self, Action as UserAction};
use crate::agent::ipc;
#[cfg(not(test))]
use crate::agent::persist::update_ui_state;
use crate::agent::persist::{
    CachedProject, CachedWorktree, Snapshot, UiState, apply_ui_state, load_snapshot, load_ui_state,
    panes_from_snapshot, ui_pane_state_is_empty,
};
use crate::agent::{Pane, PaneId, PaneStatus, kill_pane, switch_to_pane};
use crate::config::{ActionMode, Checkout, Config, View};
use crate::keymap::{Builtin, Command, Keymap, Lookup, Stroke};
use crate::preview::{FRAME_INTERVAL, Preview, Target as PreviewTarget};
use crate::summary::{self, Summaries, Summary};

const SIDEBAR: PaintId = PaintId(1);
const PREVIEW: PaintId = PaintId(3);
const MIN_SIDEBAR: u16 = 20;
const MIN_PREVIEW: u16 = 20;
const LOADING_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
enum Hit {
    Pane(String),
    /// An agent's row in a checkout's preview.
    Agent(String),
    Worktree(String, String),
    Section(Section),
    View(View),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    /// Agents parked until they need you.
    Parked,
    Stashed,
    /// Checkouts without agents.
    Idle,
}

impl Section {
    fn title(self) -> &'static str {
        match self {
            Self::Parked => "parked",
            Self::Stashed => "stashed",
            Self::Idle => "idle",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TreeItem {
    SectionSpacer,
    SectionHeader(Section, usize),
    /// Header of agents whose project is not resolved yet, by its first pane.
    Workspace(String),
    /// A non-selectable header of a project's agents in a section, by
    /// project root, with the state of the main checkout.
    ProjectGroup(Option<Section>, String),
    Pane(String),
    /// A non-selectable repository header for multiple checkouts.
    ProjectHeader(String),
    /// Project root and checkout path.
    Worktree(String, String),
}

#[derive(Debug)]
enum Msg {
    PanesLoaded {
        snapshot: Option<Snapshot>,
        ui_state: Box<UiState>,
        live: bool,
    },
    PreviewReady,
    SummaryReady,
    PaneKilled {
        pane_id: String,
        err: Option<String>,
    },
    ActionDone {
        root: String,
        path: String,
        err: Option<String>,
        leaves: bool,
    },
    SubscriptionEnded,
    DaemonChecked(Option<String>),
    Input(io::Result<Event>),
}

#[derive(Default)]
struct LatestPreview {
    frame: Mutex<Option<(PreviewTarget, String)>>,
}

impl LatestPreview {
    fn replace(&self, target: PreviewTarget, content: String) -> bool {
        let mut frame = self.frame.lock().unwrap();
        let notify = frame.is_none();
        *frame = Some((target, content));
        notify
    }

    fn take(&self) -> Option<(PreviewTarget, String)> {
        self.frame.lock().unwrap().take()
    }
}

pub fn run(tmux_session: String) -> Result<()> {
    let config = Config::load();
    let mut term = TerminalSession::builder()
        .buffer_capacity(128 * 1024)
        .focus_events(true)
        .enter_stdout()?;
    let (w, h) = term.size()?;
    let mut surface = Surface::new(w, h);
    let keymap = config.and_then(|config| Keymap::new(&config));
    let keymap = match keymap {
        Ok(loaded) => loaded,
        Err(err) => {
            return run_config_error(&mut surface, term.writer(), &format!("{err:#}"))
                .map_err(Into::into);
        }
    };

    let mut app = App::new(tmux_session);
    app.keymap = keymap;
    app.resize(w, h);
    run_loop(&mut surface, term.writer(), &mut app).map_err(Into::into)
}

fn run_config_error<W: Write>(
    surface: &mut Surface,
    writer: &mut W,
    error: &str,
) -> io::Result<()> {
    surface.set_layout(LayoutTree::leaf(PREVIEW));
    let mut scroll = 0usize;
    loop {
        surface.render(writer, |_, slice| {
            render_config_error(slice, error, &mut scroll);
        })?;
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Down | KeyCode::Char('j') => scroll = scroll.saturating_add(1),
                KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                _ => {}
            },
            Event::Resize(width, height) => surface.set_terminal_size(width, height),
            _ => {}
        }
    }
}

fn config_error_lines(error: &str, width: u16) -> Vec<String> {
    let mut lines = Vec::new();
    for mut remaining in error.lines() {
        if remaining.is_empty() {
            lines.push(String::new());
        }
        while !remaining.is_empty() {
            let line = smelt_term::grid::truncate_width(remaining, width.max(2));
            remaining = &remaining[line.len()..];
            lines.push(line);
        }
    }
    lines
}

fn render_config_error(slice: &mut GridSlice<'_>, error: &str, scroll: &mut usize) {
    let lines = config_error_lines(error, slice.width().saturating_sub(4));
    let height = slice.height().saturating_sub(6) as usize;
    *scroll = (*scroll).min(lines.len().saturating_sub(height));
    slice.put_str(
        2,
        1,
        "Configuration error",
        Style::new().fg(Color::Red).bold(),
    );
    for (row, line) in lines.iter().skip(*scroll).take(height).enumerate() {
        slice.put_str(2, row as u16 + 3, line, Style::new().fg(Color::White));
    }
    slice.put_str(
        2,
        slice.height().saturating_sub(2),
        "q / Esc: quit    j / k: scroll",
        Style::new().fg(Color::DarkGrey),
    );
}

fn run_loop<W: Write>(surface: &mut Surface, writer: &mut W, app: &mut App) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let mut dirty = true;
    // Input, and first content in place of a placeholder, draw at once;
    // other updates keep to the frame rate.
    let mut urgent = false;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut last_panes = Instant::now() - Duration::from_millis(500);
    let mut last_subscribe = Instant::now() - Duration::from_secs(1);
    let mut panes_pending = false;
    let preview_tx = tx.clone();
    let latest_preview = Arc::new(LatestPreview::default());
    let preview_mailbox = latest_preview.clone();
    let mut preview = Preview::new(FRAME_INTERVAL, move |target, content| {
        if preview_mailbox.replace(target, content) {
            let _ = preview_tx.send(Msg::PreviewReady);
        }
    });
    let summary_tx = tx.clone();
    let summaries = Summaries::new(move || {
        let _ = summary_tx.send(Msg::SummaryReady);
    });
    let _input = InputReader::start(tx.clone());
    let mut pending = None;
    let mut subscribed = false;
    let mut subscribe_pending = true;

    let mut daemon = crate::agent::daemon::Manager::new().map_err(io::Error::other)?;
    let daemon_tx = tx.clone();
    thread::spawn(move || {
        loop {
            let err = daemon
                .ensure_running()
                .and_then(|info| info.check_compatibility())
                .err()
                .map(|err| format!("{err:#}"));
            if daemon_tx.send(Msg::DaemonChecked(err)).is_err() {
                break;
            }
            thread::sleep(Duration::from_secs(3));
        }
    });
    spawn_subscribe_panes(&tx);

    loop {
        let batch_start = Instant::now();
        for msg in pending.take().into_iter().chain(rx.try_iter()) {
            match msg {
                Msg::PanesLoaded {
                    snapshot,
                    ui_state,
                    live,
                } => {
                    if live {
                        dirty |= app.loading_since.take().is_some();
                        dirty |= app.err.take().is_some();
                        subscribed = true;
                        subscribe_pending = false;
                    } else {
                        panes_pending = false;
                    }
                    if let Some(snapshot) = snapshot {
                        dirty |= app.apply_snapshot(snapshot, *ui_state);
                    }
                }
                Msg::PreviewReady => {
                    if let Some((target, content)) = latest_preview.take()
                        && app.panes.contains_key(target.pane_id.as_str())
                    {
                        let lines = preview_lines(&content);
                        let id = target.pane_id.to_string();
                        if app.previews.get(&id) != Some(&lines) {
                            urgent |= !app.previews.contains_key(&id);
                            app.previews.insert(id, lines);
                            dirty = true;
                        }
                    }
                }
                Msg::SummaryReady => {
                    if let Some((path, summary)) = summaries.take()
                        && app.summaries.get(&path) != Some(&summary)
                    {
                        urgent |= app.summaries.insert(path, summary).is_none();
                        dirty = true;
                    }
                }
                Msg::PaneKilled { pane_id, err } => {
                    if let Some(err) = err {
                        app.err = Some(err);
                        app.restore_pending_kill(&pane_id);
                    } else {
                        spawn_load_panes(&tx);
                        panes_pending = true;
                    }
                    dirty = true;
                }
                Msg::ActionDone {
                    root,
                    path,
                    err,
                    leaves,
                } => {
                    if err.is_none() && leaves {
                        app.save_state();
                        return Ok(());
                    }
                    app.finish_action(&root, &path);
                    if err.is_some() {
                        app.err = err;
                    }
                    spawn_load_panes(&tx);
                    panes_pending = true;
                    dirty = true;
                }
                Msg::DaemonChecked(err) => {
                    if app.daemon_err != err {
                        app.daemon_err = err;
                        dirty = true;
                    }
                }
                Msg::SubscriptionEnded => {
                    subscribed = false;
                    subscribe_pending = false;
                }
                Msg::Input(event) => {
                    let action = match event? {
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            dirty |= app.cancel_resize(surface);
                            app.handle_key(key, &tx)
                        }
                        Event::Mouse(mouse) => app.handle_mouse(surface, mouse),
                        Event::Resize(w, h) => {
                            surface.set_terminal_size(w, h);
                            app.resize(w, h);
                            Action::Redraw
                        }
                        Event::FocusLost => {
                            app.cancel_resize(surface);
                            Action::Redraw
                        }
                        _ => Action::None,
                    };
                    match action {
                        Action::Quit => return Ok(()),
                        Action::Redraw => {
                            dirty = true;
                            urgent = true;
                        }
                        Action::None => {}
                    }
                }
            }
            // Give rendering a turn even while producers keep the queue nonempty.
            if batch_start.elapsed() >= FRAME_INTERVAL {
                break;
            }
        }

        if !subscribed && !subscribe_pending && last_subscribe.elapsed() >= Duration::from_secs(1) {
            spawn_subscribe_panes(&tx);
            subscribe_pending = true;
            last_subscribe = Instant::now();
        }

        if !subscribed && last_panes.elapsed() >= Duration::from_millis(500) && !panes_pending {
            spawn_load_panes(&tx);
            panes_pending = true;
            last_panes = Instant::now();
        }

        preview.select(app.current_pane().map(|pane| PreviewTarget {
            pane_id: pane.pane_id.clone(),
            session: pane.session.clone(),
            lines: app.height.max(50) as usize,
            generation: app.preview_gen,
        }));
        summaries.select(app.summary_request());

        if let Some(since) = app.loading_since {
            dirty |= last_draw < since + LOADING_DELAY && since.elapsed() >= LOADING_DELAY;
        }
        if (dirty && (urgent || last_draw.elapsed() >= FRAME_INTERVAL))
            || last_draw.elapsed() >= Duration::from_secs(1)
        {
            render(surface, app, writer)?;
            dirty = false;
            urgent = false;
            last_draw = Instant::now();
        }
        let wait = if dirty {
            FRAME_INTERVAL.saturating_sub(last_draw.elapsed())
        } else {
            Duration::from_millis(250)
        };
        pending = rx.recv_timeout(wait).ok();
    }
}

struct InputReader {
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl InputReader {
    fn start(tx: mpsc::Sender<Msg>) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let thread = thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match event::poll(Duration::from_millis(100)) {
                    Ok(false) => continue,
                    Ok(true) => {
                        if tx.send(Msg::Input(event::read())).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Msg::Input(Err(err)));
                        break;
                    }
                }
            }
        });
        Self {
            stopped,
            thread: Some(thread),
        }
    }
}

impl Drop for InputReader {
    fn drop(&mut self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn load_pane_state() -> (Option<Snapshot>, UiState) {
    match ipc::get_state() {
        Ok((Some(snapshot), ui_state)) => (Some(snapshot), ui_state),
        Ok((None, ui_state)) => (load_snapshot(), ui_state),
        Err(_) => (load_snapshot(), load_ui_state()),
    }
}

fn spawn_subscribe_panes(tx: &mpsc::Sender<Msg>) {
    let tx = tx.clone();
    thread::spawn(move || {
        let _ = subscribe_panes(&tx);
        let _ = tx.send(Msg::SubscriptionEnded);
    });
}

fn subscribe_panes(tx: &mpsc::Sender<Msg>) -> Result<()> {
    ipc::check_compatibility()?;
    let mut stream = UnixStream::connect(ipc::socket_path())?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let request = serde_json::to_string(&ipc::Request::SubscribeFresh)?;
    writeln!(stream, "{request}")?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        match serde_json::from_str::<ipc::Response>(&line)? {
            ipc::Response::State {
                snapshot: Some(snapshot),
                ui_state,
            } => {
                reader.get_ref().set_read_timeout(None)?;
                send_panes_loaded(tx, Some(snapshot), ui_state, true);
            }
            ipc::Response::Error { message } => anyhow::bail!(message),
            _ => anyhow::bail!("unexpected subscription response"),
        }
    }
    Ok(())
}

fn send_panes_loaded(
    tx: &mpsc::Sender<Msg>,
    snapshot: Option<Snapshot>,
    ui_state: Box<UiState>,
    live: bool,
) {
    let _ = tx.send(Msg::PanesLoaded {
        snapshot,
        ui_state,
        live,
    });
}

fn spawn_load_panes(tx: &mpsc::Sender<Msg>) {
    let tx = tx.clone();
    thread::spawn(move || {
        let (snapshot, ui_state) = load_pane_state();
        send_panes_loaded(&tx, snapshot, Box::new(ui_state), false);
    });
}

/// Parses a captured pane. Captures keep trailing cells, so empty rows are padded rather than bare
/// newlines; the rows at the bottom that show nothing are dropped so the preview ends at the content.
fn preview_lines(content: &str) -> Vec<Line<'static>> {
    let mut lines = parse_ansi_lines(content.trim_end_matches('\n'));
    while lines.last().is_some_and(shows_nothing) {
        lines.pop();
    }
    lines
}

/// A row with no visible text, no background and no reverse video.
fn shows_nothing(line: &Line<'_>) -> bool {
    line.spans
        .iter()
        .all(|span| span.text.trim().is_empty() && span.style.bg.is_none() && !span.style.reverse)
}

fn ui_state_is_older_than(incoming: &UiState, current: &UiState) -> bool {
    match (incoming.updated_at, current.updated_at) {
        (Some(incoming), Some(current)) => incoming < current,
        (None, Some(_)) => true,
        _ => false,
    }
}

#[derive(Debug)]
enum Action {
    None,
    Redraw,
    Quit,
}

/// An action that runs in a checkout.
struct Running {
    root: String,
    path: String,
    /// The checkout's section when the action started; it stays there.
    section: Option<Section>,
    description: String,
}

struct App {
    panes: HashMap<String, Pane>,
    items: Vec<TreeItem>,
    cursor: usize,
    view: View,
    /// The selection of the hidden view, restored when it returns.
    hidden_selection: Option<TreeItem>,
    view_initialized: bool,
    /// A row to select once it appears, until the user moves the cursor.
    wanted: Option<TreeItem>,
    /// An action that waits for the user to confirm it.
    confirmation: Option<(UserAction, actions::Target)>,
    /// Actions that run in the background and keep the list open.
    running: Vec<Running>,
    /// The last captured preview of each agent, shown until a fresh one arrives.
    previews: HashMap<String, Vec<Line<'static>>>,
    preview_gen: u64,
    /// The Git summary of each checkout selected so far, by path, shown
    /// until a fresh one arrives.
    summaries: HashMap<String, Summary>,
    snapshot_generation: u64,
    snapshot_revision: u64,
    project_win_width: HashMap<String, usize>,
    width: u16,
    height: u16,
    sidebar: Split,
    show_help: bool,
    /// Keys pressed so far toward a longer binding.
    pending: Vec<Stroke>,
    expanded_section: Option<Section>,
    keymap: Keymap,
    projects: Vec<CachedProject>,
    pending_forgotten: Vec<String>,
    count: usize,
    err: Option<String>,
    daemon_err: Option<String>,
    loading_since: Option<Instant>,
    ui_state: UiState,
    pending_unread_changes: HashMap<String, bool>,
    pending_kills: HashMap<String, Pane>,
    hits: HitRegistry<Hit>,
    _tmux_session: String,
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
    fn new(tmux_session: String) -> Self {
        let snapshot = load_snapshot();
        let ui_state = load_ui_state();
        let mut app = Self {
            panes: HashMap::new(),
            items: Vec::new(),
            cursor: 0,
            view: View::Agents,
            hidden_selection: None,
            view_initialized: false,
            wanted: None,
            confirmation: None,
            running: Vec::new(),
            previews: HashMap::new(),
            preview_gen: 1,
            summaries: HashMap::new(),
            snapshot_generation: 0,
            snapshot_revision: 0,
            project_win_width: HashMap::new(),
            width: 0,
            height: 0,
            sidebar: sidebar_split(ui_state.sidebar_width),
            show_help: false,
            pending: Vec::new(),
            expanded_section: None,
            keymap: Keymap::default(),
            projects: Vec::new(),
            pending_forgotten: Vec::new(),
            count: 0,
            err: None,
            daemon_err: None,
            loading_since: Some(Instant::now()),
            ui_state,
            pending_unread_changes: HashMap::new(),
            pending_kills: HashMap::new(),
            hits: HitRegistry::new(),
            _tmux_session: tmux_session,
        };
        app.focus_startup_session();
        if let Some(snapshot) = snapshot {
            app.apply_snapshot(snapshot, app.ui_state.clone());
        }
        app
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        if self.sidebar.preferred_size() == SplitSize::Cells(0) {
            self.sidebar
                .set_preferred_size(SplitSize::Cells((width / 4).max(MIN_SIDEBAR)));
        }
    }

    fn layout(&self) -> LayoutTree {
        LayoutTree::split(
            self.sidebar.clone(),
            LayoutTree::leaf(SIDEBAR),
            LayoutTree::leaf(PREVIEW),
        )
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

    fn apply_snapshot(&mut self, snapshot: Snapshot, ui_state: UiState) -> bool {
        if snapshot.revision < self.snapshot_revision {
            return false;
        }
        self.snapshot_revision = snapshot.revision;
        let ui_is_older = ui_state_is_older_than(&ui_state, &self.ui_state);
        let ui_changed = !ui_is_older && ui_state.updated_at != self.ui_state.updated_at;
        if !ui_is_older {
            self.ui_state = ui_state;
        }
        if snapshot.generation == self.snapshot_generation && !ui_changed {
            return false;
        }
        self.projects = snapshot.projects.clone();
        let mut panes = panes_from_snapshot(&snapshot);
        apply_ui_state(&mut panes, &self.ui_state);
        self.hide_pending_kills(&mut panes);
        self.snapshot_generation = snapshot.generation;
        self.replace_panes(panes);
        true
    }

    fn replace_panes(&mut self, panes: Vec<Pane>) {
        let selected_item = self.items.get(self.cursor).cloned();
        self.panes = panes
            .into_iter()
            .map(|p| (p.pane_id.to_string(), p))
            .collect();
        self.previews.retain(|id, _| self.panes.contains_key(id));
        let projects = &self.projects;
        self.summaries.retain(|path, _| {
            projects
                .iter()
                .any(|project| project.worktrees.iter().any(|tree| &tree.path == path))
        });
        if !self.view_initialized && (!self.panes.is_empty() || !self.projects.is_empty()) {
            self.view_initialized = true;
            self.view = if self.panes.is_empty() {
                View::Projects
            } else {
                View::Agents
            };
        }
        let wanted = self.wanted.take();
        if let Some(item) = wanted.clone().filter(|item| self.item_exists(item)) {
            self.select_item(item);
        } else {
            if let Some(item) = selected_item.as_ref().filter(|item| self.item_exists(item))
                && !matches!(item, TreeItem::SectionHeader(_, _))
            {
                self.expanded_section = self.item_section(item);
            }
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
                        Some(TreeItem::SectionHeader(_, _))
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

    fn rebuild_items(&mut self) {
        if self.view == View::Projects {
            self.items = self.project_items();
            return;
        }
        let panes: Vec<&Pane> = self.panes.values().collect();
        let mut project_win_width: HashMap<String, usize> = HashMap::new();
        for p in &panes {
            if !p.project_root.is_empty() {
                let label = pane_label(p);
                let width = display_width(&label);
                project_win_width
                    .entry(p.project_root.clone())
                    .and_modify(|current| *current = (*current).max(width))
                    .or_insert(width);
            }
        }
        self.project_win_width = project_win_width;
        self.items = self.agent_items(false);
    }

    /// Checkouts by section: those with active agents, those whose agents are
    /// all stashed, then those without agents. A project with several
    /// checkouts in a section gets a header there.
    fn project_items(&self) -> Vec<TreeItem> {
        let mut projects: Vec<_> = self.known_projects().collect();
        projects.sort_by(|a, b| a.short.cmp(&b.short).then(a.root.cmp(&b.root)));
        let mut items = Vec::new();
        for section in [None, Some(Section::Stashed), Some(Section::Idle)] {
            let groups: Vec<(&CachedProject, Vec<&CachedWorktree>)> = projects
                .iter()
                .map(|project| {
                    let trees = project
                        .worktrees
                        .iter()
                        .filter(|tree| self.checkout_section(&project.root, &tree.path) == section)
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
            for (project, trees) in groups {
                if trees.len() > 1 {
                    items.push(TreeItem::ProjectHeader(project.root.clone()));
                }
                items.extend(
                    trees
                        .into_iter()
                        .map(|tree| TreeItem::Worktree(project.root.clone(), tree.path.clone())),
                );
            }
        }
        items
    }

    fn checkout_agents<'a>(
        &'a self,
        root: &'a str,
        path: &'a str,
    ) -> impl Iterator<Item = &'a Pane> {
        self.panes
            .values()
            .filter(move |pane| pane.is_in(root, path))
    }

    /// The checkout's agent that needs you most, first in sidebar order on
    /// a tie. Its glyph marks the checkout, and Enter opens it.
    fn most_urgent_agent<'a>(&'a self, root: &'a str, path: &'a str) -> Option<&'a Pane> {
        self.checkout_agents(root, path)
            .min_by_key(|pane| (urgency(pane), pane.order))
    }

    /// A checkout's agents in sidebar order.
    fn checkout_rows(&self, root: &str, path: &str) -> Vec<&Pane> {
        let mut panes: Vec<&Pane> = self
            .panes
            .values()
            .filter(|pane| pane.is_in(root, path))
            .collect();
        panes.sort_by_key(|pane| pane.order);
        panes
    }

    /// The Git checkout whose summary the preview shows, if any. A linked
    /// worktree is compared with its main checkout's branch.
    fn summary_request(&self) -> Option<summary::Request> {
        if self.confirmation.is_some() || self.show_help {
            return None;
        }
        let (project, tree) = self.current_worktree()?;
        if tree.branch.is_empty() {
            return None;
        }
        let base = (tree.path != project.root)
            .then(|| self.worktree(&project.root, &project.root))
            .flatten()
            .map(|(_, main)| main.branch.clone())
            .filter(|branch| !branch.is_empty() && branch != "detached");
        Some(summary::Request {
            path: tree.path.clone(),
            base,
        })
    }

    /// Where a checkout is listed. A checkout with agents follows them. The
    /// main checkout and checkouts without agents join the most active
    /// checkout of their project, so a project stays together; only projects
    /// without agents are idle.
    fn checkout_section(&self, root: &str, path: &str) -> Option<Section> {
        let own = self.own_section(root, path);
        if path != root && own != Some(Section::Idle) {
            return own;
        }
        let Some(project) = self.projects.iter().find(|project| project.root == root) else {
            return own;
        };
        project
            .worktrees
            .iter()
            .map(|tree| self.own_section(root, &tree.path))
            .min_by_key(|section| match section {
                None => 0,
                Some(Section::Parked) => 1,
                Some(Section::Stashed) => 2,
                Some(Section::Idle) => 3,
            })
            .unwrap_or(own)
    }

    /// A checkout's own section. While an action runs there, it stays where
    /// it was when the action started.
    fn own_section(&self, root: &str, path: &str) -> Option<Section> {
        match self.running_in(root, path) {
            Some(running) => running.section,
            None => self.agents_section(root, path),
        }
    }

    fn running_in(&self, root: &str, path: &str) -> Option<&Running> {
        self.running
            .iter()
            .find(|running| running.root == root && running.path == path)
    }

    /// A checkout's state by its agents: active while one of them is not
    /// stashed, stashed when all are, idle without agents.
    fn agents_section(&self, root: &str, path: &str) -> Option<Section> {
        let mut agents = self.checkout_agents(root, path).peekable();
        if agents.peek().is_none() {
            Some(Section::Idle)
        } else if agents.all(|pane| pane.stashed) {
            Some(Section::Stashed)
        } else {
            None
        }
    }

    /// Whether the checkout shares its section with another checkout of its
    /// project, so it is listed under a project header.
    fn checkout_grouped(&self, project: &CachedProject, tree: &CachedWorktree) -> bool {
        let section = self.checkout_section(&project.root, &tree.path);
        project
            .worktrees
            .iter()
            .filter(|other| self.checkout_section(&project.root, &other.path) == section)
            .count()
            > 1
    }

    fn item_section(&self, item: &TreeItem) -> Option<Section> {
        match item {
            TreeItem::Pane(id) => self.panes.get(id).and_then(|pane| self.pane_section(pane)),
            TreeItem::Worktree(root, path) => self.checkout_section(root, path),
            _ => None,
        }
    }

    fn item_exists(&self, item: &TreeItem) -> bool {
        match item {
            TreeItem::Pane(id) => self.panes.contains_key(id),
            TreeItem::Worktree(root, path) => self.worktree(root, path).is_some(),
            _ => false,
        }
    }

    fn agent_items(&self, expand_sections: bool) -> Vec<TreeItem> {
        let panes: Vec<&Pane> = self.panes.values().collect();
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        enum GroupKey {
            Project(String),
            Workspace(String),
        }

        struct Group<'a> {
            key: GroupKey,
            header_id: String,
            sort_order: usize,
            panes: Vec<&'a Pane>,
        }

        let mut items = Vec::new();
        for section in [None, Some(Section::Parked), Some(Section::Stashed)] {
            if let Some(section) = section {
                let count = panes
                    .iter()
                    .filter(|p| self.pane_section(p) == Some(section))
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
            for p in panes
                .iter()
                .copied()
                .filter(|p| self.pane_section(p) == section)
            {
                let key = if !p.project_root.is_empty() {
                    GroupKey::Project(p.project_root.clone())
                } else {
                    GroupKey::Workspace(p.path.clone())
                };
                if let Some(&idx) = group_index.get(&key) {
                    let group = &mut groups[idx];
                    if p.order < group.sort_order {
                        group.sort_order = p.order;
                        group.header_id = p.pane_id.to_string();
                    }
                    group.panes.push(p);
                } else {
                    group_index.insert(key.clone(), groups.len());
                    groups.push(Group {
                        key,
                        header_id: p.pane_id.to_string(),
                        sort_order: p.order,
                        panes: vec![p],
                    });
                }
            }

            groups.sort_by(|a, b| a.sort_order.cmp(&b.sort_order).then(a.key.cmp(&b.key)));
            for mut group in groups {
                group
                    .panes
                    .sort_by(|a, b| a.order.cmp(&b.order).then(a.target.cmp(&b.target)));
                items.push(match group.key {
                    GroupKey::Project(root) => TreeItem::ProjectGroup(section, root),
                    GroupKey::Workspace(_) => TreeItem::Workspace(group.header_id),
                });
                items.extend(
                    group
                        .panes
                        .into_iter()
                        .map(|p| TreeItem::Pane(p.pane_id.to_string())),
                );
            }
        }
        items
    }

    /// The agent to show for a checkout: `previous` if it runs there,
    /// otherwise the first one in sidebar order, closed sections included.
    fn agent_in(&self, checkout: &TreeItem, previous: Option<&TreeItem>) -> Option<TreeItem> {
        let TreeItem::Worktree(root, path) = checkout else {
            return None;
        };
        let runs_there = |item: &TreeItem| {
            matches!(item, TreeItem::Pane(id)
                if self.panes.get(id).is_some_and(|pane| pane.is_in(root, path)))
        };
        previous
            .filter(|item| runs_there(item))
            .cloned()
            .or_else(|| self.agent_items(true).into_iter().find(runs_there))
    }

    /// Shows `view`, selecting the counterpart of the current row: an agent's
    /// checkout, or an agent in the selected checkout. Without one, the view
    /// returns to its previous selection.
    fn switch_view(&mut self, view: View) -> Action {
        if self.view == view {
            return Action::None;
        }
        let leaving = self.items.get(self.cursor).cloned();
        let previous = self.hidden_selection.take().or_else(|| {
            (view == View::Agents && !self.ui_state.selected_pane_id.is_empty())
                .then(|| TreeItem::Pane(self.ui_state.selected_pane_id.clone()))
        });
        let counterpart = match view {
            View::Projects => self
                .current_worktree()
                .map(|(project, tree)| TreeItem::Worktree(project.root.clone(), tree.path.clone()))
                .or_else(|| {
                    self.current_pane().map(|pane| {
                        TreeItem::Worktree(pane.project_root.clone(), pane.checkout.clone())
                    })
                }),
            View::Agents => leaving
                .as_ref()
                .and_then(|checkout| self.agent_in(checkout, previous.as_ref())),
        };
        self.hidden_selection = leaving;
        self.wanted = None;
        self.view = view;
        self.view_initialized = true;
        self.pending.clear();
        self.count = 0;
        self.show_help = false;
        match counterpart.or(previous) {
            Some(selected) => self.select_item(selected),
            None => self.focus_startup_session(),
        }
        self.preview_gen += 1;
        self.save_state();
        Action::Redraw
    }

    /// Selects `item` and opens its section, or selects the closest row
    /// until `item` appears.
    fn select_item(&mut self, item: TreeItem) {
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

    fn worktree(&self, root: &str, path: &str) -> Option<(&CachedProject, &CachedWorktree)> {
        let project = self.projects.iter().find(|project| project.root == root)?;
        Some((
            project,
            project.worktrees.iter().find(|tree| tree.path == path)?,
        ))
    }

    /// A project's main checkout, from the project cache or, until the cache
    /// knows the project, from one of its agents.
    fn main_checkout(&self, root: &str) -> Option<(CachedProject, CachedWorktree)> {
        if let Some((project, tree)) = self.worktree(root, root) {
            return Some((project.clone(), tree.clone()));
        }
        let pane = self.panes.values().find(|pane| pane.project_root == root)?;
        let tree = CachedWorktree {
            path: root.to_string(),
            branch: pane.project_branch.clone(),
            dirty: pane.project_dirty,
            ..CachedWorktree::default()
        };
        let project = CachedProject {
            root: root.to_string(),
            short: pane.project_short.clone(),
            worktrees: vec![tree.clone()],
        };
        Some((project, tree))
    }

    fn current_worktree(&self) -> Option<(&CachedProject, &CachedWorktree)> {
        let TreeItem::Worktree(root, path) = self.items.get(self.cursor)? else {
            return None;
        };
        self.worktree(root, path)
    }

    /// Selects `selected` again after the rows changed. A checkout that is
    /// gone gives way to the closest row of its project, or to the project's
    /// main checkout when no such row is open; anything else to the row now
    /// at its place.
    fn restore_selection(&mut self, selected: Option<&TreeItem>) {
        if let Some(cursor) =
            selected.and_then(|selected| self.items.iter().position(|item| item == selected))
        {
            self.cursor = cursor;
            return;
        }
        if let Some(TreeItem::Worktree(root, path)) = selected {
            let same_project = (0..self.items.len())
                .filter(|&i| matches!(&self.items[i], TreeItem::Worktree(r, _) if r == root))
                .min_by_key(|&i| i.abs_diff(self.cursor));
            if let Some(cursor) = same_project {
                self.cursor = cursor;
                return;
            }
            if path != root && self.known_projects().any(|project| &project.root == root) {
                self.select_item(TreeItem::Worktree(root.clone(), root.clone()));
                return;
            }
        }
        self.cursor = nearest_pane(&self.items, self.cursor);
    }

    fn current_pane(&self) -> Option<&Pane> {
        match self.items.get(self.cursor)? {
            TreeItem::Pane(id) => self.panes.get(id),
            _ => None,
        }
    }

    fn current_pane_mut(&mut self) -> Option<&mut Pane> {
        let id = match self.items.get(self.cursor)? {
            TreeItem::Pane(id) => id.clone(),
            _ => return None,
        };
        self.panes.get_mut(&id)
    }

    fn known_projects(&self) -> impl Iterator<Item = &CachedProject> {
        self.projects.iter().filter(|project| {
            (self.ui_state.projects.contains(&project.root) || self.has_agents(&project.root))
                && !self.pending_forgotten.contains(&project.root)
        })
    }

    /// Whether any agent runs in the project at `root`.
    fn has_agents(&self, root: &str) -> bool {
        self.panes.values().any(|pane| pane.project_root == root)
    }

    /// Where an action runs: the selected checkout, which in Agents is the
    /// selected agent's, in the agent's session, or that project's main
    /// checkout. Non-Git agents use their working directory.
    fn action_target(&self, checkout: Checkout) -> Option<actions::Target> {
        let mut target = if let Some((project, tree)) = self.current_worktree() {
            actions::Target {
                session: None,
                path: tree.path.clone(),
                root: project.root.clone(),
                branch: tree.branch.clone(),
                agent: self.usual_agent(&project.root),
            }
        } else {
            let pane = self.current_pane()?;
            let path = Some(&pane.checkout)
                .filter(|checkout| !checkout.is_empty())
                .unwrap_or(&pane.path);
            let root = Some(&pane.project_root)
                .filter(|root| !root.is_empty())
                .unwrap_or(path);
            actions::Target {
                session: Some(pane.session.clone()),
                path: path.clone(),
                root: root.clone(),
                branch: pane.git_branch.clone(),
                agent: Some(pane.provider.clone()).filter(|provider| !provider.is_empty()),
            }
        };
        if checkout == Checkout::Main && target.path != target.root {
            target.branch = self
                .main_checkout(&target.root)
                .map(|(_, tree)| tree.branch)
                .unwrap_or_default();
            target.path = target.root.clone();
        }
        Some(target)
    }

    /// The agent new agents in a project start: the one most of its agents
    /// run, else the one most agents run anywhere. Ties go to the oldest agent.
    fn usual_agent(&self, root: &str) -> Option<String> {
        let most_used = |in_project: bool| {
            let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
            for pane in self.panes.values() {
                if pane.provider.is_empty() || (in_project && pane.project_root != root) {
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

    /// Runs `action` in its checkout, after asking when it wants
    /// confirmation.
    fn run_action(&mut self, action: UserAction, tx: &mpsc::Sender<Msg>) -> Action {
        let Some(target) = self.action_target(action.checkout) else {
            return Action::None;
        };
        if !action.applies_to(&target.path, &target.root)
            || self.running_in(&target.root, &target.path).is_some()
        {
            return Action::None;
        }
        if action.confirm {
            self.confirmation = Some((action, target));
            return Action::Redraw;
        }
        self.run_confirmed(action, target, tx);
        Action::None
    }

    fn run_confirmed(
        &mut self,
        action: UserAction,
        target: actions::Target,
        tx: &mpsc::Sender<Msg>,
    ) {
        let leaves = action.leaves();
        // A background command shows on its checkout until the list has
        // refreshed after it; other modes run in front of the user.
        if action.mode == ActionMode::Run {
            self.running.push(Running {
                section: self.own_section(&target.root, &target.path),
                root: target.root.clone(),
                path: target.path.clone(),
                description: action.description.clone(),
            });
        }
        let agents: Vec<PaneId> = if action.stop_agents {
            self.checkout_agents(&target.root, &target.path)
                .map(|pane| pane.pane_id.clone())
                .collect()
        } else {
            Vec::new()
        };
        for id in &agents {
            if let Some(pane) = self.panes.remove(id.as_str()) {
                self.pending_unread_changes.remove(id.as_str());
                self.pending_kills.insert(id.to_string(), pane);
            }
        }
        self.refresh_items();
        let tx = tx.clone();
        let (root, path) = (target.root.clone(), target.path.clone());
        thread::spawn(move || {
            let err = agents
                .iter()
                .try_for_each(kill_pane)
                .context("stop agents")
                .and_then(|()| actions::run(&action, &target))
                .err()
                .map(|err| format!("{err:#}"));
            // Actions often change git state; refresh before the next draw. A
            // list that is about to close skips it and quits at once.
            if err.is_some() || !leaves {
                let _ = crate::agent::watch::refresh_once();
            }
            let _ = tx.send(Msg::ActionDone {
                root,
                path,
                err,
                leaves,
            });
        });
    }

    /// Ends the running state of the action in a checkout.
    fn finish_action(&mut self, root: &str, path: &str) {
        self.running
            .retain(|running| running.root != root || running.path != path);
        self.refresh_items();
    }

    /// Rebuilds the rows after a local change, keeping the selected row, or
    /// the row now at its place when it is gone.
    fn refresh_items(&mut self) {
        let selected = self.items.get(self.cursor).cloned();
        self.rebuild_items();
        self.restore_selection(selected.as_ref());
        if self.items.get(self.cursor) != selected.as_ref() {
            self.preview_gen += 1;
        }
    }

    fn forget_current_project(&mut self) -> bool {
        let Some(root) = self
            .current_worktree()
            .map(|(project, _)| project.root.clone())
        else {
            return false;
        };
        if self.has_agents(&root) {
            return false;
        }
        self.pending_forgotten.push(root);
        self.rebuild_items();
        self.select_cursor(nearest_pane(&self.items, self.cursor), false);
        self.preview_gen += 1;
        self.save_state();
        true
    }

    fn find_pane_by_id(&self, pane_id: &str) -> Option<usize> {
        self.items
            .iter()
            .position(|it| matches!(it, TreeItem::Pane(id) if id == pane_id))
    }

    fn focus_startup_session(&mut self) {
        if self.view == View::Projects {
            let saved = self.projects.iter().find_map(|project| {
                project
                    .worktrees
                    .iter()
                    .find(|tree| {
                        tree.path == self.ui_state.selected_worktree
                            && self.checkout_section(&project.root, &tree.path)
                                != Some(Section::Stashed)
                    })
                    .map(|tree| TreeItem::Worktree(project.root.clone(), tree.path.clone()))
            });
            self.expanded_section = saved.as_ref().and_then(|item| self.item_section(item));
            self.rebuild_items();
            match saved.and_then(|saved| self.items.iter().position(|item| *item == saved)) {
                Some(cursor) => self.cursor = cursor,
                None => {
                    let first = self.items.iter().position(|item| {
                        selectable(item)
                            && !matches!(item, TreeItem::SectionHeader(Section::Stashed, _))
                            && self.item_section(item) != Some(Section::Stashed)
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
        let selected = self
            .items
            .iter()
            .find_map(|item| {
                let TreeItem::Pane(id) = item else {
                    return None;
                };
                let pane = &self.panes[id];
                (!pane.stashed && pane.status.is_unread()).then(|| id.clone())
            })
            .or_else(|| {
                self.panes
                    .get(&self.ui_state.selected_pane_id)
                    .filter(|pane| !pane.stashed)
                    .map(|pane| pane.pane_id.to_string())
            })
            .or_else(|| {
                self.agent_items(true)
                    .into_iter()
                    .find_map(|item| match item {
                        TreeItem::Pane(id) if !self.panes[&id].stashed => Some(id),
                        _ => None,
                    })
            })
            .unwrap_or_default();
        if let Some(section) = self
            .panes
            .get(&selected)
            .and_then(|pane| self.pane_section(pane))
            && !self.section_is_expanded(section)
        {
            self.expanded_section = Some(section);
            self.rebuild_items();
        }
        if let Some(cursor) = self.find_pane_by_id(&selected) {
            self.cursor = cursor;
        } else {
            self.cursor = 0;
        }
    }

    fn focus_first_session(&mut self) {
        let first = self
            .items
            .iter()
            .position(|item| matches!(item, TreeItem::Pane(_) | TreeItem::SectionHeader(_, _)))
            .or_else(|| first_pane(&self.items))
            .unwrap_or(0);
        self.select_cursor(first, false);
    }

    fn remove_current_pane(&mut self) -> Option<PaneId> {
        let pane = self.current_pane()?.clone();
        let pane_id = pane.pane_id.clone();
        let pane_key = pane_id.to_string();
        self.pending_unread_changes.remove(&pane_key);
        self.pending_kills.insert(pane_key.clone(), pane);
        self.panes.remove(&pane_key);
        self.rebuild_items();
        self.select_cursor(nearest_pane(&self.items, self.cursor), false);
        self.preview_gen += 1;
        Some(pane_id)
    }

    fn restore_pending_kill(&mut self, pane_id: &str) {
        let Some(pane) = self.pending_kills.remove(pane_id) else {
            return;
        };
        self.expanded_section = self.pane_section(&pane);
        self.panes.insert(pane_id.to_string(), pane);
        self.rebuild_items();
        self.cursor = self
            .find_pane_by_id(pane_id)
            .unwrap_or_else(|| nearest_pane(&self.items, self.cursor));
        self.preview_gen += 1;
    }

    fn hide_pending_kills(&mut self, panes: &mut Vec<Pane>) {
        let alive: HashMap<String, bool> = panes
            .iter()
            .map(|pane| (pane.pane_id.to_string(), true))
            .collect();
        self.pending_kills.retain(|id, _| alive.contains_key(id));
        panes.retain(|pane| !self.pending_kills.contains_key(pane.pane_id.as_str()));
    }

    fn pane_section(&self, pane: &Pane) -> Option<Section> {
        if pane.stashed {
            Some(Section::Stashed)
        } else if pane.status.is_working() && pane.parked_since.is_some() {
            Some(Section::Parked)
        } else {
            None
        }
    }

    /// Sections open only while the cursor is in them.
    fn section_is_expanded(&self, section: Section) -> bool {
        self.expanded_section == Some(section)
    }

    fn collapse_section(&mut self, section: Section) -> bool {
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

    fn select_cursor(&mut self, cursor: usize, backwards: bool) {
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

    fn collapse_unfocused_section(&mut self) {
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

    fn toggle_current_parking(&mut self) -> Action {
        let previous_cursor = self.cursor;
        let Some(pane) = self.current_pane_mut() else {
            return Action::None;
        };
        if pane.stashed || !pane.status.is_working() {
            return Action::None;
        }
        let parked = pane.parked_since.is_none();
        if parked && pane.park_epoch.is_none() {
            return Action::None;
        }
        pane.parked_since = if parked { pane.park_epoch } else { None };
        let id = pane.pane_id.to_string();
        // Parking a session that waits for you acknowledges it.
        if parked && pane.status == PaneStatus::WaitingUnread {
            pane.status = PaneStatus::Waiting;
            self.pending_unread_changes.insert(id.clone(), false);
        }
        self.rebuild_items();
        self.cursor = if parked {
            nearest_pane(&self.items, previous_cursor)
        } else {
            self.find_pane_by_id(&id)
                .unwrap_or_else(|| nearest_pane(&self.items, previous_cursor))
        };
        self.select_cursor(self.cursor, false);
        self.preview_gen += 1;
        self.save_state();
        Action::Redraw
    }

    fn toggle_current_stash(&mut self) -> Option<bool> {
        let previous_cursor = self.cursor;
        let (pane_id, stashed) = {
            let pane = self.current_pane_mut()?;
            pane.stashed = !pane.stashed;
            pane.parked_since = None;
            (pane.pane_id.to_string(), pane.stashed)
        };
        if !stashed {
            self.expanded_section = self.current_pane().and_then(|pane| self.pane_section(pane));
        }
        self.rebuild_items();
        self.cursor = if stashed {
            nearest_pane(&self.items, previous_cursor)
        } else {
            self.find_pane_by_id(&pane_id)
                .unwrap_or_else(|| nearest_pane(&self.items, previous_cursor))
        };
        self.select_cursor(self.cursor, false);
        Some(stashed)
    }

    /// Stashes or unstashes every agent of the selected checkout.
    fn set_checkout_stashed(&mut self, stashed: bool) -> bool {
        let Some(TreeItem::Worktree(root, path)) = self.items.get(self.cursor).cloned() else {
            return false;
        };
        let mut changed = false;
        for pane in self
            .panes
            .values_mut()
            .filter(|pane| pane.is_in(&root, &path))
        {
            changed |= pane.stashed != stashed;
            pane.stashed = stashed;
            pane.parked_since = None;
        }
        if !changed {
            return false;
        }
        let previous_cursor = self.cursor;
        let checkout = TreeItem::Worktree(root, path);
        if !stashed {
            self.expanded_section = self.item_section(&checkout);
        }
        self.rebuild_items();
        self.cursor = match self.items.iter().position(|item| *item == checkout) {
            Some(cursor) if !stashed => cursor,
            _ => nearest_pane(&self.items, previous_cursor),
        };
        self.select_cursor(self.cursor, false);
        self.preview_gen += 1;
        self.save_state();
        true
    }

    fn handle_confirmation_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<Msg>) -> Action {
        match key.code {
            KeyCode::Char('y') => {
                if let Some((action, target)) = self.confirmation.take() {
                    self.run_confirmed(action, target, tx);
                }
                Action::Redraw
            }
            KeyCode::Char('n' | 'q') | KeyCode::Esc => {
                self.confirmation = None;
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    fn handle_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<Msg>) -> Action {
        if self.confirmation.is_some() {
            return self.handle_confirmation_key(key, tx);
        }
        let stroke = Stroke::from(key);
        // Esc gives up a pending sequence or count before it can quit.
        if stroke == Stroke::key(KeyCode::Esc) && (!self.pending.is_empty() || self.count > 0) {
            self.pending.clear();
            self.count = 0;
            return Action::Redraw;
        }
        if self.pending.is_empty()
            && let Some(digit) = stroke.digit()
            && (self.count > 0 || digit != 0)
        {
            self.count = self.count.saturating_mul(10).saturating_add(digit as usize);
            return Action::None;
        }
        let was_pending = !self.pending.is_empty();
        self.pending.push(stroke);
        let mut command = self.keymap.lookup(&self.pending, self.view);
        // A key that breaks a sequence starts over on its own.
        if command == Lookup::Unbound && self.pending.len() > 1 {
            self.pending = vec![stroke];
            command = self.keymap.lookup(&self.pending, self.view);
        }
        let command = match command {
            Lookup::Pending => return Action::Redraw,
            Lookup::Run(command) => Some(command.clone()),
            Lookup::Unbound => None,
        };
        self.pending.clear();
        let count = std::mem::take(&mut self.count).max(1);
        let action = match command {
            Some(Command::Builtin(builtin)) => self.run_builtin(builtin, count, tx),
            Some(Command::Action(action)) => self.run_action(action, tx),
            None => Action::None,
        };
        // The keys that could follow a sequence go away with it.
        match action {
            Action::None if was_pending => Action::Redraw,
            action => action,
        }
    }

    fn run_builtin(&mut self, builtin: Builtin, count: usize, tx: &mpsc::Sender<Msg>) -> Action {
        match builtin {
            Builtin::SwitchView => self.switch_view(self.view.other()),
            Builtin::Down | Builtin::Up => {
                let backwards = builtin == Builtin::Up;
                for _ in 0..count {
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
                Action::Redraw
            }
            Builtin::First => {
                self.select_cursor(first_pane(&self.items).unwrap_or(0), false);
                self.preview_gen += 1;
                Action::Redraw
            }
            Builtin::Last => {
                self.select_cursor(last_pane(&self.items).unwrap_or(0), true);
                self.preview_gen += 1;
                Action::Redraw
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
                    return Action::None;
                }
                self.select_cursor(cursor, backwards);
                self.preview_gen += 1;
                Action::Redraw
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
                    let TreeItem::Pane(id) = item else {
                        continue;
                    };
                    let pane = &self.panes[id];
                    if self.pane_section(pane) != section {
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
                    return Action::None;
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
                    return Action::None;
                }
                self.select_cursor(cursor, backwards);
                self.preview_gen += 1;
                Action::Redraw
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
                    Action::Redraw
                } else {
                    Action::None
                }
            }
            Builtin::Open => self.open_current(tx),
            Builtin::ToggleRead => self.toggle_current_read(),
            Builtin::MarkAllRead => self.mark_all_read(),
            Builtin::Stash | Builtin::Unstash if self.view == View::Projects => {
                let stashed = builtin == Builtin::Stash
                    && self.current_worktree().is_some_and(|(project, tree)| {
                        self.agents_section(&project.root, &tree.path) != Some(Section::Stashed)
                    });
                if self.set_checkout_stashed(stashed) {
                    Action::Redraw
                } else {
                    Action::None
                }
            }
            Builtin::Stash => match self.toggle_current_stash() {
                Some(stashed) => {
                    if stashed {
                        self.preview_gen += 1;
                    }
                    self.save_state();
                    Action::Redraw
                }
                None => Action::None,
            },
            Builtin::Unstash => {
                if self.current_pane().is_some_and(|pane| pane.stashed) {
                    self.toggle_current_stash();
                    self.save_state();
                    Action::Redraw
                } else {
                    Action::None
                }
            }
            Builtin::Park => self.toggle_current_parking(),
            Builtin::KillAgent => self.kill_current_agent(tx),
            Builtin::Remove => {
                let linked = self
                    .current_worktree()
                    .is_some_and(|(project, tree)| tree.path != project.root);
                if linked {
                    self.run_action(actions::delete_worktree(), tx)
                } else if self.forget_current_project() {
                    Action::Redraw
                } else {
                    Action::None
                }
            }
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
                Action::Redraw
            }
            Builtin::Help => {
                self.show_help = !self.show_help;
                Action::Redraw
            }
            Builtin::Quit => {
                self.save_state();
                Action::Quit
            }
        }
    }

    fn toggle_current_read(&mut self) -> Action {
        let Some(p) = self.current_pane_mut() else {
            return Action::None;
        };
        let (unread, status) = match p.status {
            PaneStatus::Idle => (true, PaneStatus::Unread),
            PaneStatus::Unread => (false, PaneStatus::Idle),
            PaneStatus::Waiting => (true, PaneStatus::WaitingUnread),
            PaneStatus::WaitingUnread => (false, PaneStatus::Waiting),
            PaneStatus::Busy => return Action::None,
        };
        p.status = status;
        let id = p.pane_id.to_string();
        self.pending_unread_changes.insert(id, unread);
        self.save_state();
        Action::Redraw
    }

    fn mark_all_read(&mut self) -> Action {
        let mut changed = Vec::new();
        for p in self.panes.values_mut() {
            let read = match p.status {
                PaneStatus::Unread => PaneStatus::Idle,
                PaneStatus::WaitingUnread => PaneStatus::Waiting,
                _ => continue,
            };
            p.status = read;
            changed.push(p.pane_id.to_string());
        }
        if changed.is_empty() {
            return Action::None;
        }
        for id in changed {
            self.pending_unread_changes.insert(id, false);
        }
        self.save_state();
        Action::Redraw
    }

    fn kill_current_agent(&mut self, tx: &mpsc::Sender<Msg>) -> Action {
        let Some(pane_id) = self.remove_current_pane() else {
            return Action::None;
        };
        let tx = tx.clone();
        thread::spawn(move || {
            let err = kill_pane(&pane_id).err().map(|e| e.to_string());
            let _ = tx.send(Msg::PaneKilled {
                pane_id: pane_id.to_string(),
                err,
            });
        });
        Action::Redraw
    }

    /// Runs the action bound to `a`, which opens an agent in the selected checkout.
    fn open_new_agent(&mut self, tx: &mpsc::Sender<Msg>) -> Action {
        match self.keymap.lookup(&[Stroke::char('a')], self.view) {
            Lookup::Run(Command::Action(action)) => self.run_action(action.clone(), tx),
            _ => Action::None,
        }
    }

    /// Opens the selected row: an agent, or the most urgent agent of a
    /// checkout, which its glyph shows. A checkout without agents starts one
    /// instead.
    fn open_current(&mut self, tx: &mpsc::Sender<Msg>) -> Action {
        let pane = match self.items.get(self.cursor) {
            Some(TreeItem::SectionHeader(_, _)) => {
                self.select_cursor(self.cursor, false);
                self.preview_gen += 1;
                return Action::Redraw;
            }
            Some(TreeItem::Worktree(root, path)) => self.most_urgent_agent(root, path),
            _ => self.current_pane(),
        };
        match pane.map(|pane| pane.pane_id.to_string()) {
            Some(id) => self.open_agent(&id),
            None if self.current_worktree().is_some() => self.open_new_agent(tx),
            None => Action::None,
        }
    }

    /// Reads the agent, switches tmux to it and quits.
    fn open_agent(&mut self, id: &str) -> Action {
        let Some(pane) = self.panes.get(id) else {
            return Action::None;
        };
        let pane_id = pane.pane_id.clone();
        let unread = pane.status.is_unread();
        if let Err(err) = switch_to_pane(&pane_id) {
            self.err = Some(format!("{err:#}"));
            return Action::Redraw;
        }
        // Opening reads the agent, even one marked unread with Space.
        if unread {
            self.pending_unread_changes.insert(id.to_string(), false);
        }
        self.save_state();
        Action::Quit
    }

    fn handle_mouse(&mut self, surface: &mut Surface, mouse: MouseEvent) -> Action {
        if self.confirmation.is_some() {
            return Action::None;
        }
        if let Some(response) = surface.handle_mouse(mouse) {
            self.apply_split_response(&response);
            return Action::Redraw;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && surface.active_split().is_none()
            && let Some(hit) = self.hits.hit(mouse.column, mouse.row).cloned()
        {
            let (idx, section) = match hit {
                Hit::View(view) => return self.switch_view(view),
                Hit::Pane(id) => (self.find_pane_by_id(&id), None),
                Hit::Agent(id) => return self.open_agent(&id),
                Hit::Worktree(root, path) => {
                    let checkout = TreeItem::Worktree(root, path);
                    if let Some(idx) = self.items.iter().position(|row| *row == checkout) {
                        self.select_cursor(idx, false);
                        self.preview_gen += 1;
                        return Action::Redraw;
                    }
                    return Action::None;
                }
                Hit::Section(section) => (
                    self.items.iter().position(
                        |item| matches!(item, TreeItem::SectionHeader(s, _) if *s == section),
                    ),
                    Some(section),
                ),
            };
            let Some(idx) = idx else { return Action::None };
            if let Some(section) = section {
                if !self.section_is_expanded(section) || !self.collapse_section(section) {
                    self.select_cursor(idx, false);
                }
                self.preview_gen += 1;
                return Action::Redraw;
            }
            self.select_cursor(idx, false);
            return match self.current_pane().map(|pane| pane.pane_id.to_string()) {
                Some(id) => self.open_agent(&id),
                None => Action::Redraw,
            };
        }
        Action::None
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

    fn update_saved_state(&self, state: &mut UiState) {
        for p in self.panes.values() {
            if !state.panes.contains_key(p.pane_id.as_str())
                && let Some(ui) = state.panes.remove(&p.target)
            {
                state.panes.insert(p.pane_id.to_string(), ui);
            }
        }
        state.panes.retain(|id, _| self.panes.contains_key(id));
        for p in self.panes.values() {
            let entry = state.panes.entry(p.pane_id.to_string()).or_default();
            entry.stashed = p.stashed;
            entry.parked_since = p.parked_since;
            if let Some(unread) = self.pending_unread_changes.get(p.pane_id.as_str()) {
                if p.status.is_waiting() {
                    entry.read_epoch = if *unread { None } else { p.park_epoch };
                } else {
                    entry.forced_unread = *unread;
                    entry.read_content_hash = (!*unread).then(|| p.content_hash.clone());
                }
            }
        }
        state.panes.retain(|_, ui| !ui_pane_state_is_empty(ui));
        match self.view {
            View::Agents => {
                state.selected_pane_id = self
                    .current_pane()
                    .map(|pane| pane.pane_id.to_string())
                    .unwrap_or_default();
            }
            View::Projects => {
                state.selected_worktree = self
                    .current_worktree()
                    .map(|(_, tree)| tree.path.clone())
                    .unwrap_or_default();
            }
        }
        match &self.hidden_selection {
            Some(TreeItem::Pane(id)) if self.view == View::Projects => {
                state.selected_pane_id.clone_from(id);
            }
            Some(TreeItem::Worktree(_, path)) if self.view == View::Agents => {
                state.selected_worktree.clone_from(path);
            }
            _ => {}
        }
        state.sidebar_width = self.sidebar_width();
        state
            .projects
            .retain(|root| !self.pending_forgotten.contains(root));
    }

    #[cfg(not(test))]
    fn save_state(&mut self) {
        if let Ok(state) = update_ui_state(|state| self.update_saved_state(state)) {
            self.ui_state = state;
            self.pending_unread_changes.clear();
            self.pending_forgotten.clear();
        }
    }

    #[cfg(test)]
    fn save_state(&mut self) {
        let mut state = self.ui_state.clone();
        self.update_saved_state(&mut state);
        self.ui_state = state;
        self.pending_unread_changes.clear();
        self.pending_forgotten.clear();
    }
}

fn render<W: Write>(surface: &mut Surface, app: &mut App, out: &mut W) -> io::Result<()> {
    app.hits.clear();
    surface.set_layout(app.layout());
    surface.render(out, |id, slice| {
        if id == SIDEBAR {
            render_sidebar(slice, app);
        } else if id == PREVIEW {
            render_preview(slice, app);
        }
    })?;
    Ok(())
}

fn render_sidebar(slice: &mut GridSlice<'_>, app: &mut App) {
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
    let err = app.daemon_err.as_ref().or(app.err.as_ref());
    let status_height = if err.is_some() {
        slice.height().saturating_sub(1).min(3)
    } else {
        0
    };
    let status_top = slice.height().saturating_sub(status_height);
    let list_height = status_top.saturating_sub(1);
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
                View::Agents => "No active agents",
                View::Projects => "No known projects",
            };
            slice.put_str(2, 1, message, Style::new().fg(Color::DarkGrey));
        }
        return;
    }
    let h = list_height as usize;
    let start = visible_start(app.items.len(), app.cursor, h);
    let end = (start + h).min(app.items.len());
    let origin = slice.grid_rect();
    let width = slice.width();
    for (row, idx) in (start..end).enumerate() {
        render_tree_item(
            slice,
            row as u16 + 1,
            width,
            &app.items[idx],
            idx == app.cursor,
            app,
        );
        let hit = match &app.items[idx] {
            TreeItem::Pane(id) => Some(Hit::Pane(id.clone())),
            TreeItem::Worktree(root, path) => Some(Hit::Worktree(root.clone(), path.clone())),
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
        TreeItem::Workspace(id) => {
            if let Some(p) = app.panes.get(id) {
                render_header_row(
                    slice,
                    row,
                    width,
                    HeaderRow {
                        name: &p.short_path,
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
        TreeItem::ProjectGroup(section, root) => {
            let Some((project, main)) = app.main_checkout(root) else {
                return;
            };
            CheckoutRow {
                indent: "",
                status: Status::None,
                label: &project.short,
                label_style: Style::new().fg(Color::White).bold(),
                muted: *section == Some(Section::Stashed),
                tree: &main,
                show_branch: true,
                running: app.running_in(root, root),
                selected,
            }
            .render(slice, row, width);
        }
        TreeItem::Pane(id) => {
            if let Some(p) = app.panes.get(id) {
                render_pane_row(slice, row, width, p, selected, app);
            }
        }
        TreeItem::ProjectHeader(root) => {
            if let Some(project) = app.projects.iter().find(|p| &p.root == root) {
                slice.put_str(
                    1,
                    row,
                    &truncate_width(&project.short, width.saturating_sub(2) as usize),
                    Style::new().fg(Color::White),
                );
            }
        }
        TreeItem::Worktree(root, path) => {
            if let Some((project, tree)) = app.worktree(root, path) {
                let grouped = app.checkout_grouped(project, tree);
                let agent = app.most_urgent_agent(root, path);
                let (indent, label) = if grouped {
                    ("  ", checkout_name(tree))
                } else {
                    ("", project.short.clone())
                };
                CheckoutRow {
                    indent,
                    status: agent.map_or(Status::Blank, |pane| {
                        let (glyph, color) = status_glyph(pane, selected);
                        Status::Glyph(glyph, color)
                    }),
                    label: &label,
                    label_style: Style::new().fg(if agent.is_some() {
                        Color::White
                    } else {
                        Color::AnsiValue(250)
                    }),
                    muted: false,
                    tree,
                    show_branch: !grouped,
                    running: app.running_in(root, path),
                    selected,
                }
                .render(slice, row, width);
            }
        }
    }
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

/// One checkout: after `indent`, an optional status column and its label on
/// the left; branch, `*` for changes and the distance to upstream on the
/// right. A muted row is grey; a running action also greys the row and
/// replaces the right side with its description.
struct CheckoutRow<'a> {
    indent: &'a str,
    status: Status,
    label: &'a str,
    label_style: Style,
    muted: bool,
    tree: &'a CachedWorktree,
    show_branch: bool,
    running: Option<&'a Running>,
    selected: bool,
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
    fn render(self, slice: &mut GridSlice<'_>, row: u16, width: u16) {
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
        let name_avail = (width as usize)
            .saturating_sub(display_width(&right) + 3 + display_width(self.indent) + status_w);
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
    name: &'a str,
    branch: &'a str,
    dirty: bool,
    style: Style,
    branch_style: Style,
}

fn render_header_row(slice: &mut GridSlice<'_>, row: u16, width: u16, header: HeaderRow<'_>) {
    let HeaderRow {
        name,
        branch,
        dirty,
        style,
        branch_style,
    } = header;
    let avail = width.saturating_sub(2) as usize;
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
/// (orange) or idle, `✓` completed. Stashed agents are grey.
fn status_glyph(p: &Pane, selected: bool) -> (char, Color) {
    let color = if p.stashed && !selected {
        Color::AnsiValue(242)
    } else {
        match p.status {
            PaneStatus::Busy | PaneStatus::Waiting => Color::Rgb {
                r: 217,
                g: 119,
                b: 6,
            },
            PaneStatus::Unread | PaneStatus::WaitingUnread => Color::Rgb {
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
    } else if matches!(p.status, PaneStatus::Idle | PaneStatus::Waiting) {
        '○'
    } else {
        '●'
    };
    (glyph, color)
}

/// How much an agent needs you, most first: unread news, a question, work in
/// progress, then nothing. Stashed agents come after all others.
fn urgency(p: &Pane) -> (bool, u8) {
    let rank = match p.status {
        PaneStatus::Unread | PaneStatus::WaitingUnread => 0,
        PaneStatus::Waiting => 1,
        PaneStatus::Busy => 2,
        PaneStatus::Idle => 3,
    };
    (p.stashed, rank)
}

fn render_pane_row(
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
    let mut worktree = if !p.short_path.is_empty() && p.path != p.project_root {
        p.short_path.clone()
    } else {
        String::new()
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
    if let Some(target_w) = app.project_win_width.get(&p.project_root)
        && *target_w > display_width(&win_label)
    {
        let aligned = 2 + *target_w - display_width(&win_label);
        if remaining >= aligned + 2 {
            sep_w = aligned;
        }
    }

    let mut worktree_rendered = String::new();
    if !worktree.is_empty() && remaining >= sep_w + 2 {
        let avail = remaining - sep_w;
        if display_width(&worktree) > avail {
            worktree = truncate_width(&worktree, avail);
        }
        worktree_rendered = format!("{}{}", " ".repeat(sep_w), worktree);
    }
    let gap = remaining.saturating_sub(display_width(&worktree_rendered));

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
    if !worktree_rendered.is_empty() {
        col = slice.put_str(col, row, &worktree_rendered, dim_style);
    }
    col = slice.put_str(col, row, &" ".repeat(gap), dim_style);
    let _ = slice.put_str(col, row, &elapsed, dim_style);
}

fn pane_label(p: &Pane) -> String {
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

/// The preview, with the keys that can follow a pending sequence over its
/// bottom.
fn render_preview(slice: &mut GridSlice<'_>, app: &mut App) {
    render_preview_content(slice, app);
    render_pending_keys(slice, app);
}

/// The keys that complete the pending sequence, under a rule titled with
/// the keys pressed so far, at the bottom of the preview.
fn render_pending_keys(slice: &mut GridSlice<'_>, app: &App) {
    if app.pending.is_empty() {
        return;
    }
    let next = app.keymap.continuations(&app.pending, app.view);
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
    if let Some((action, target)) = &app.confirmation {
        render_confirmation(slice, app, action, target);
        return;
    }
    if app.show_help {
        render_help(slice, app);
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
        .and_then(|pane| app.previews.get(pane.pane_id.as_str()))
        .filter(|lines| !lines.is_empty());
    let Some(lines) = lines else {
        slice.put_str(1, 1, "loading preview…", Style::new().fg(Color::DarkGrey));
        return;
    };
    let h = slice.height() as usize;
    let start = lines.len().saturating_sub(h);
    for (row, line) in lines.iter().skip(start).take(h).enumerate() {
        slice.put_line(0, row as u16, line);
    }
}

/// Asks to confirm an action, listing what it may lose: uncommitted changes,
/// unpushed commits, and the agents it stops.
fn render_confirmation(
    slice: &mut GridSlice<'_>,
    app: &App,
    action: &UserAction,
    target: &actions::Target,
) {
    let dim = Style::new().fg(Color::DarkGrey);
    let warning = Style::new().fg(Color::Red);
    let key = Style::new().fg(Color::Yellow).bold();
    slice.put_str(
        2,
        1,
        &format!("{}?", action.description),
        Style::new().fg(Color::White).bold(),
    );
    slice.put_str(2, 2, &target.path, dim);
    if !target.branch.is_empty() {
        slice.put_str(
            2,
            3,
            &format!("branch {}", target.branch),
            Style::new().fg(Color::Green),
        );
    }
    let mut row = 5;
    let tree = app
        .worktree(&target.root, &target.path)
        .map(|(_, tree)| tree);
    if tree.is_some_and(|tree| tree.dirty) {
        slice.put_str(2, row, "! uncommitted changes", warning);
        row += 1;
    }
    if let Some(ahead) = tree.map(|tree| tree.ahead).filter(|ahead| *ahead > 0) {
        slice.put_str(2, row, &format!("! {ahead} commits not pushed"), warning);
        row += 1;
    }
    if action.stop_agents {
        let mut agents: Vec<_> = app.checkout_agents(&target.root, &target.path).collect();
        agents.sort_by_key(|pane| pane.order);
        if !agents.is_empty() {
            let count = agents.len();
            let noun = if count == 1 { "agent" } else { "agents" };
            slice.put_str(2, row, &format!("! stops {count} {noun}"), warning);
            row += 1;
            for pane in agents {
                slice.put_str(4, row, &pane_label(pane), dim);
                row += 1;
            }
        }
    }
    row += 1;
    slice.put_str(2, row, "y", key);
    slice.put_str(12, row, "confirm", dim);
    slice.put_str(2, row + 1, "n/esc", key);
    slice.put_str(12, row + 1, "cancel", dim);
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
    heading: Vec<(String, Style)>,
    rows: Vec<Row>,
}

/// One line of a block: text on the left, an optional note on the right.
struct Row {
    spans: Vec<(String, Style)>,
    note: Option<(String, Style)>,
    hit: Option<Hit>,
}

impl Row {
    fn text(text: impl Into<String>, style: Style) -> Self {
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
    let mut col = slice.put_str(2, 1, &project.short, Style::new().fg(Color::White).bold());
    col = slice.put_str(col, 1, "  ", dim);
    slice.put_str(col, 1, &checkout_state(tree), Style::new().fg(Color::Green));
    slice.put_str(2, 2, &tree.path, dim);
    let mut top = 4;
    if let Some(running) = app.running_in(&project.root, &tree.path) {
        slice.put_str(2, 3, &format!("{}…", running.description), dim);
        top += 1;
    }

    let mut blocks = Vec::new();
    let agents = app.checkout_rows(&project.root, &tree.path);
    if !agents.is_empty() {
        blocks.push(agents_block(&agents));
    }
    if !tree.branch.is_empty() {
        match app.summaries.get(&tree.path) {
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
                hit: Some(Hit::Agent(pane.pane_id.to_string())),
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

fn render_empty_preview(slice: &mut GridSlice<'_>, app: &App) {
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
            "Projects appear after an agent runs in them. Tab returns to Agents.",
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
    let mut rows = app.keymap.builtin_help(app.view);
    rows.push(("[n]".to_string(), "repeat a move or resize n times"));
    rows.push(("drag".to_string(), "resize sidebar"));
    let builtin_rows = rows.len();
    let actions = app
        .keymap
        .bindings(app.view)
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

fn provider_style(provider: &str) -> Style {
    let color = match provider {
        "claude" => Color::Rgb {
            r: 217,
            g: 119,
            b: 6,
        },
        "codex" => Color::Rgb {
            r: 209,
            g: 213,
            b: 219,
        },
        "gemini" => Color::Rgb {
            r: 16,
            g: 185,
            b: 129,
        },
        "kimi" => Color::Rgb {
            r: 0,
            g: 119,
            b: 182,
        },
        "opencode" => Color::Rgb {
            r: 6,
            g: 182,
            b: 212,
        },
        "smelt" => Color::Rgb {
            r: 234,
            g: 179,
            b: 8,
        },
        _ => Color::DarkGrey,
    };
    Style::new().fg(color)
}

fn elapsed_label(p: &Pane) -> String {
    if p.status == PaneStatus::Busy {
        return String::new();
    }
    let Some(t) = p.last_active else {
        return String::new();
    };
    let secs = (chrono::Utc::now() - t).num_seconds().max(0);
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

fn display_width(s: &str) -> usize {
    usize::from(smelt_term::display_width(s))
}

fn truncate_width(s: &str, max: usize) -> String {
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

fn visible_start(len: usize, cursor: usize, height: usize) -> usize {
    if len <= height || cursor < height / 2 {
        0
    } else if cursor + height / 2 >= len {
        len - height
    } else {
        cursor - height / 2
    }
}

/// Rows the cursor can stop on.
fn selectable(item: &TreeItem) -> bool {
    row_in_section(item) || matches!(item, TreeItem::SectionHeader(_, _))
}

/// The first row of a project within its section: the first agent below a
/// project header in Agents, or the project's first checkout in Projects.
fn project_start(items: &[TreeItem], index: usize) -> bool {
    let previous = index.checked_sub(1).map(|previous| &items[previous]);
    match &items[index] {
        TreeItem::Pane(_) => matches!(
            previous,
            Some(TreeItem::ProjectGroup(_, _) | TreeItem::Workspace(_))
        ),
        TreeItem::Worktree(root, _) => {
            !matches!(previous, Some(TreeItem::Worktree(previous, _)) if previous == root)
        }
        _ => false,
    }
}

/// Rows that belong to a section: agents and checkouts.
fn row_in_section(item: &TreeItem) -> bool {
    matches!(item, TreeItem::Pane(_) | TreeItem::Worktree(_, _))
}

fn first_pane(items: &[TreeItem]) -> Option<usize> {
    items.iter().position(selectable)
}

fn last_pane(items: &[TreeItem]) -> Option<usize> {
    items.iter().rposition(selectable)
}

fn next_pane(items: &[TreeItem], from: usize) -> usize {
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

fn prev_pane(items: &[TreeItem], from: usize) -> usize {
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

fn nearest_pane(items: &[TreeItem], from: usize) -> usize {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_keeps_erase_painted_rows_and_drops_empty_trailing_ones() {
        let painted = "\x1b[48;2;10;10;10mab    \n      \n\x1b[0m\n      \n";
        let lines = preview_lines(painted);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].width(), 6);
        assert!(lines[1].spans.iter().all(|s| s.style.bg.is_some()));
    }

    #[test]
    fn preview_drops_blank_rows_with_the_default_background() {
        assert_eq!(preview_lines("one\ntwo\n    \n    \n").len(), 2);
        assert!(preview_lines("   \n   ").is_empty());
    }

    fn pane(id: &str, order: usize) -> Pane {
        Pane {
            target: format!("session:1.{order}"),
            path: "/workspace".to_string(),
            order,
            ..Pane::new(PaneId::parse(id).unwrap())
        }
    }

    /// A busy agent parked until it needs you.
    fn parked(id: &str, order: usize) -> Pane {
        let at = chrono::Utc::now();
        Pane {
            status: PaneStatus::Busy,
            park_epoch: Some(at),
            parked_since: Some(at),
            ..pane(id, order)
        }
    }

    fn app_with_panes(panes: Vec<Pane>) -> App {
        let mut app = App {
            panes: panes
                .into_iter()
                .map(|pane| (pane.pane_id.to_string(), pane))
                .collect(),
            items: Vec::new(),
            cursor: 0,
            view: View::Agents,
            hidden_selection: None,
            view_initialized: false,
            wanted: None,
            confirmation: None,
            running: Vec::new(),
            previews: HashMap::new(),
            preview_gen: 0,
            summaries: HashMap::new(),
            snapshot_generation: 0,
            snapshot_revision: 0,
            project_win_width: HashMap::new(),
            width: 0,
            height: 0,
            sidebar: sidebar_split(0),
            show_help: false,
            pending: Vec::new(),
            expanded_section: None,
            keymap: Keymap::new(&Config::default()).unwrap(),
            projects: Vec::new(),
            pending_forgotten: Vec::new(),
            count: 0,
            err: None,
            daemon_err: None,
            loading_since: None,
            ui_state: UiState::default(),
            pending_unread_changes: HashMap::new(),
            pending_kills: HashMap::new(),
            hits: HitRegistry::new(),
            _tmux_session: String::new(),
        };
        app.focus_startup_session();
        app
    }

    fn snapshot_with_pane(revision: u64, generation: u64, pane: Pane) -> Snapshot {
        let mut cached = crate::agent::persist::cache_panes(std::slice::from_ref(&pane));
        cached[0].last_status = Some(pane.status.as_i32());
        Snapshot {
            revision,
            generation,
            panes: cached,
            ..Snapshot::default()
        }
    }

    #[test]
    fn saved_state_merges_current_changes_without_losing_read_state() {
        use crate::agent::persist::UiPaneState;

        let mut first = pane("%1", 0);
        first.stashed = true;
        first.content_hash = "current".into();
        let mut app = app_with_panes(vec![first, pane("%2", 1)]);
        app.cursor = app.find_pane_by_id("%2").unwrap();
        app.pending_unread_changes.insert("%1".into(), false);
        let mut state = UiState::default();
        state.panes.insert(
            app.panes["%1"].target.clone(),
            UiPaneState {
                forced_unread: true,
                ..UiPaneState::default()
            },
        );
        state.panes.insert(
            "%2".into(),
            UiPaneState {
                read_content_hash: Some("other-client-read".into()),
                ..UiPaneState::default()
            },
        );
        state.panes.insert("%99".into(), UiPaneState::default());

        app.update_saved_state(&mut state);
        assert_eq!(state.panes.len(), 2);
        assert!(state.panes["%1"].stashed);
        assert!(!state.panes["%1"].forced_unread);
        assert_eq!(
            state.panes["%1"].read_content_hash.as_deref(),
            Some("current")
        );
        assert_eq!(
            state.panes["%2"].read_content_hash.as_deref(),
            Some("other-client-read")
        );
        assert_eq!(state.selected_pane_id, "%2");
    }

    #[test]
    fn saved_state_removes_empty_entries_after_unstash() {
        let mut app = app_with_panes(vec![pane("%1", 0)]);
        let mut state = UiState::default();
        app.panes.get_mut("%1").unwrap().stashed = true;
        app.update_saved_state(&mut state);
        assert!(state.panes["%1"].stashed);
        app.panes.get_mut("%1").unwrap().stashed = false;
        app.update_saved_state(&mut state);
        assert!(state.panes.is_empty());
        app.pending_unread_changes.insert("%1".into(), true);
        app.update_saved_state(&mut state);
        assert!(state.panes["%1"].forced_unread);
        assert!(state.panes["%1"].read_content_hash.is_none());
    }

    #[test]
    fn config_error_wrap_preserves_diagnostic_and_unicode() {
        let lines = config_error_lines("path/配置.toml\n\nunknown option", 8);
        assert!(lines.iter().all(|line| display_width(line) <= 8));
        assert!(lines.iter().any(String::is_empty));
        assert_eq!(lines.concat(), "path/配置.tomlunknown option");
        assert_eq!(config_error_lines("配置", 0), vec!["配", "置"]);
    }

    #[test]
    fn config_error_scroll_is_clamped_after_resize() {
        let error = "first\nsecond\nthird\nfourth";
        let mut scroll = usize::MAX;
        let mut grid = smelt_term::grid::Grid::new(50, 8);
        render_config_error(
            &mut grid.slice_mut(Rect::new(0, 0, 50, 8)),
            error,
            &mut scroll,
        );
        assert_eq!(scroll, 2);
        let mut grid = smelt_term::grid::Grid::new(80, 24);
        render_config_error(
            &mut grid.slice_mut(Rect::new(0, 0, 80, 24)),
            error,
            &mut scroll,
        );
        assert_eq!(scroll, 0);
        for size in [0, 1, 2] {
            let mut grid = smelt_term::grid::Grid::new(size, size);
            render_config_error(
                &mut grid.slice_mut(Rect::new(0, 0, size, size)),
                error,
                &mut scroll,
            );
        }
    }

    #[test]
    fn add_without_selected_session_does_nothing() {
        let mut app = app_with_panes(Vec::new());
        let (tx, _rx) = mpsc::channel();
        assert!(matches!(
            app.handle_key(KeyEvent::from(KeyCode::Char('a')), &tx),
            Action::None
        ));
        assert!(app.err.is_none());
    }

    #[test]
    fn slow_ui_receives_latest_preview_with_one_wakeup() {
        let latest = LatestPreview::default();
        let mut wakeups = 0;
        for generation in 0..1000 {
            wakeups += usize::from(latest.replace(
                PreviewTarget {
                    pane_id: PaneId::parse("%1").unwrap(),
                    session: "test".into(),
                    lines: 50,
                    generation,
                },
                format!("frame {generation}"),
            ));
        }
        assert_eq!(wakeups, 1);
        let (target, content) = latest.take().unwrap();
        assert_eq!(target.generation, 999);
        assert_eq!(content, "frame 999");
        assert!(latest.take().is_none());
        assert!(latest.replace(target, "next frame".into()));
        assert_eq!(latest.take().unwrap().1, "next frame");
    }

    #[test]
    fn late_cached_snapshot_cannot_undo_fresh_status() {
        let mut app = app_with_panes(Vec::new());
        let mut busy = pane("%1", 0);
        busy.status = PaneStatus::Busy;
        assert!(app.apply_snapshot(snapshot_with_pane(5, 3, busy), UiState::default()));
        assert!(!app.apply_snapshot(snapshot_with_pane(4, 2, pane("%1", 0)), UiState::default()));
        assert_eq!(app.current_pane().unwrap().status, PaneStatus::Busy);
        assert_eq!(app.snapshot_revision, 5);
    }

    #[test]
    fn revision_advances_even_when_display_generation_does_not() {
        let mut app = app_with_panes(Vec::new());
        assert!(app.apply_snapshot(snapshot_with_pane(10, 5, pane("%1", 0)), UiState::default()));
        assert!(!app.apply_snapshot(snapshot_with_pane(12, 5, pane("%1", 0)), UiState::default()));
        assert_eq!(app.snapshot_revision, 12);
        assert!(!app.apply_snapshot(snapshot_with_pane(11, 6, pane("%2", 0)), UiState::default()));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(app.snapshot_generation, 5);
    }

    #[test]
    fn old_ui_state_cannot_reapply_a_removed_stash_entry() {
        let mut app = app_with_panes(Vec::new());
        let now = chrono::Utc::now();
        let current = UiState {
            updated_at: Some(now),
            ..UiState::default()
        };
        assert!(app.apply_snapshot(snapshot_with_pane(1, 1, pane("%1", 0)), current));
        let stale = UiState {
            updated_at: Some(now - chrono::Duration::seconds(1)),
            panes: HashMap::from([(
                "%1".into(),
                crate::agent::persist::UiPaneState {
                    stashed: true,
                    ..Default::default()
                },
            )]),
            ..UiState::default()
        };
        assert!(app.apply_snapshot(snapshot_with_pane(2, 2, pane("%1", 0)), stale));
        assert!(!app.panes["%1"].stashed);
        assert!(app.ui_state.panes.is_empty());
    }

    #[test]
    fn tab_background_includes_padding_and_projects_align_with_tab_text() {
        let mut agent = pane("%1", 0);
        agent.project_root = "/repo".into();
        agent.checkout = "/repo".into();
        let mut app = checkout_app(vec![agent]);
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        let mut grid = smelt_term::grid::Grid::new(40, 12);
        render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 40, 12)), &mut app);
        let header: String = (0..40)
            .map(|col| grid.cell(col, 0).symbol.as_str())
            .collect();
        assert_eq!(header, format!("{:<40}", " Agents  Projects "));
        for col in 8..18 {
            assert_eq!(grid.cell(col, 0).style.bg, Some(Color::DarkGrey));
        }
        assert_ne!(grid.cell(7, 0).style.bg, Some(Color::DarkGrey));
        assert_eq!(grid.cell(1, 0).symbol.as_str(), "A");
        assert_eq!(grid.cell(1, 1).symbol.as_str(), "r");
        assert_eq!(grid.cell(1, 1).style.fg, Some(Color::White));
        app.switch_view(View::Agents);
        let mut grid = smelt_term::grid::Grid::new(40, 12);
        render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 40, 12)), &mut app);
        for col in 0..8 {
            assert_eq!(grid.cell(col, 0).style.bg, Some(Color::DarkGrey));
        }
        assert_ne!(grid.cell(8, 0).style.bg, Some(Color::DarkGrey));
    }

    #[test]
    fn empty_startup_delays_loading_until_needed() {
        let mut app = app_with_panes(Vec::new());
        for (loading_since, expected) in [
            (Some(Instant::now() + Duration::from_secs(1)), ""),
            (Some(Instant::now() - LOADING_DELAY), "Loading sessions..."),
            (None, "No active agents"),
        ] {
            app.loading_since = loading_since;
            let mut grid = smelt_term::grid::Grid::new(100, 12);
            render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 40, 12)), &mut app);
            render_empty_preview(&mut grid.slice_mut(Rect::new(40, 0, 60, 12)), &app);
            let text = (1..12)
                .map(|row| {
                    (0..100)
                        .map(|col| grid.cell(col, row).symbol.as_str())
                        .collect::<String>()
                })
                .collect::<String>();
            if expected.is_empty() {
                assert!(text.trim().is_empty());
            } else {
                assert!(text.contains(expected));
            }
            assert!(!text.contains("Error:"));
            assert!(!text.contains("Refreshing"));
            if loading_since.is_some() {
                assert!(!text.contains("No active agents"));
                assert!(!text.contains("Start a supported agent"));
            }
        }
    }

    #[test]
    fn recovery_error_keeps_sessions_visible_above_bounded_status_area() {
        let mut cached = pane("%1", 0);
        cached.window_name = "cached".into();
        let mut app = app_with_panes(vec![cached]);
        app.daemon_err =
            Some("validate installed executable: replacement validation timed out".into());
        let mut grid = smelt_term::grid::Grid::new(25, 8);
        render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 25, 8)), &mut app);
        let text = |start, end| {
            (start..end)
                .map(|row| {
                    (0..25)
                        .map(|column| grid.cell(column, row).symbol.as_str())
                        .collect::<String>()
                })
                .collect::<String>()
        };
        assert!(text(0, 5).contains("cached"));
        assert!(!text(0, 5).contains("Error:"));
        assert!(text(5, 8).starts_with("Error:"));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    }

    #[test]
    fn sidebar_survives_terminal_shrink_and_restore() {
        let mut app = app_with_panes(vec![pane("%1", 0)]);
        let mut surface = Surface::new(120, 24);
        app.resize(120, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        let preferred = surface.paint_rect(SIDEBAR).unwrap().width;
        for width in [60, 39, 20, 3, 2, 1, 0, 120] {
            surface.set_terminal_size(width, 24);
            app.resize(width, 24);
            render(&mut surface, &mut app, &mut Vec::new()).unwrap();
            assert!(surface.paint_rect(SIDEBAR).unwrap().width <= width);
        }
        assert_eq!(surface.paint_rect(SIDEBAR).unwrap().width, preferred);
    }

    #[test]
    fn sidebar_restores_preference_after_temporary_clamp() {
        let mut app = app_with_panes(vec![pane("%1", 0)]);
        let mut surface = Surface::new(200, 24);
        app.resize(200, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        assert_eq!(surface.paint_rect(SIDEBAR).unwrap().width, 50);
        surface.set_terminal_size(60, 24);
        app.resize(60, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        surface.set_terminal_size(200, 24);
        app.resize(200, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        assert_eq!(surface.paint_rect(SIDEBAR).unwrap().width, 50);
    }

    #[test]
    fn sidebar_keys_mouse_and_saved_width_share_bounds() {
        let mut app = app_with_panes(vec![pane("%1", 0)]);
        let mut surface = Surface::new(120, 24);
        let (tx, _rx) = mpsc::channel();
        app.resize(120, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        let cursor = app.cursor;
        for ch in ['3', 'L'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        }
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        assert_eq!(surface.paint_rect(SIDEBAR).unwrap().width, 36);
        assert_eq!(app.ui_state.sidebar_width, 36);
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(
            app.handle_mouse(
                &mut surface,
                mouse(MouseEventKind::Down(MouseButton::Left), 36)
            ),
            Action::Redraw
        ));
        assert_eq!(surface.active_split(), Some(app.sidebar.id()));
        app.handle_mouse(
            &mut surface,
            mouse(MouseEventKind::Drag(MouseButton::Left), 50),
        );
        assert_eq!(
            app.ui_state.sidebar_width, 36,
            "save only at gesture completion"
        );
        app.handle_mouse(
            &mut surface,
            mouse(MouseEventKind::Up(MouseButton::Left), 54),
        );
        assert_eq!(
            app.ui_state.sidebar_width, 54,
            "final pointer position is applied"
        );
        assert_eq!(surface.active_split(), None);
        assert_eq!(app.cursor, cursor);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        app.handle_mouse(
            &mut surface,
            mouse(MouseEventKind::Down(MouseButton::Left), 54),
        );
        app.handle_mouse(
            &mut surface,
            mouse(MouseEventKind::Drag(MouseButton::Left), u16::MAX),
        );
        assert!(app.cancel_resize(&mut surface));
        app.handle_key(KeyEvent::new(KeyCode::Char('H'), KeyModifiers::NONE), &tx);
        assert_eq!(surface.active_split(), None);
        assert_eq!(app.sidebar_width(), 97);
        assert!(matches!(
            app.handle_mouse(
                &mut surface,
                mouse(MouseEventKind::Drag(MouseButton::Left), 30)
            ),
            Action::None
        ));
        surface.set_terminal_size(39, 24);
        app.resize(39, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        app.save_state();
        assert_eq!(app.ui_state.sidebar_width, 97);
        surface.set_terminal_size(160, 24);
        app.resize(160, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        assert_eq!(surface.paint_rect(SIDEBAR).unwrap().width, 97);
    }

    #[test]
    fn preview_shows_each_agents_last_capture_across_moves_and_view_switches() {
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
        app.focus_startup_session();
        app.previews
            .insert("%1".into(), parse_ansi_lines("first agent"));
        let text = |app: &mut App| {
            let mut grid = smelt_term::grid::Grid::new(40, 4);
            render_preview(&mut grid.slice_mut(Rect::new(0, 0, 40, 4)), app);
            (0..4)
                .flat_map(|row| (0..40).map(move |col| (col, row)))
                .map(|(col, row)| grid.cell(col, row).symbol.as_str().to_string())
                .collect::<String>()
        };
        assert!(text(&mut app).contains("first agent"));
        let (tx, _rx) = mpsc::channel();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &tx);
        assert!(text(&mut app).contains("loading preview"));
        app.handle_key(KeyEvent::from(KeyCode::Char('k')), &tx);
        app.switch_view(View::Projects);
        app.switch_view(View::Agents);
        assert!(text(&mut app).contains("first agent"));
    }

    #[test]
    fn preview_ansi_graphemes_survive_resize_and_clip_at_pane_boundary() {
        let mut app = app_with_panes(vec![pane("%1", 0)]);
        app.cursor = app.find_pane_by_id("%1").unwrap();
        app.previews.insert(
            "%1".into(),
            parse_ansi_lines("\x1b[31me\x1b[32m\u{301}界 tail"),
        );
        let mut surface = Surface::new(80, 8);
        app.resize(80, 8);
        let mut output = Vec::new();
        render(&mut surface, &mut app, &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains("e\u{301}"),
            "combining mark stays on its base across ANSI spans"
        );
        assert!(output.contains('界'));
        for width in [22, 3, 2, 80] {
            surface.set_terminal_size(width, 8);
            app.resize(width, 8);
            render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        }
        assert_eq!(truncate_width("e\u{301}界tail", 4), "e\u{301}界…");
        assert_eq!(truncate_width("界tail", 1), "…");
        assert_eq!(truncate_width("界tail", 0), "");
        assert_eq!(display_width("e\u{301}界"), 3);
    }

    #[test]
    fn removing_pane_returns_stable_tmux_id() {
        let mut selected = pane("%42", 0);
        selected.target = "session:9.1".to_string();
        let mut app = app_with_panes(vec![selected]);
        app.cursor = app.find_pane_by_id("%42").unwrap();

        assert_eq!(
            app.remove_current_pane().as_ref().map(PaneId::as_str),
            Some("%42")
        );
    }

    #[test]
    fn attention_motion_stays_in_selected_section_and_falls_back_to_work() {
        for section in [None, Some(Section::Parked), Some(Section::Stashed)] {
            for has_unread in [false, true] {
                let mut panes = Vec::new();
                for (group, group_section) in [None, Some(Section::Parked), Some(Section::Stashed)]
                    .into_iter()
                    .enumerate()
                {
                    for member in 0..4 {
                        let mut agent =
                            parked(&format!("%{}", group * 4 + member + 1), group * 4 + member);
                        agent.stashed = group_section == Some(Section::Stashed);
                        if group_section != Some(Section::Parked) {
                            agent.parked_since = None;
                        }
                        // Other sections always have unread news to test isolation.
                        agent.status = match member {
                            0 if has_unread || group_section != section => {
                                PaneStatus::WaitingUnread
                            }
                            1 => PaneStatus::Waiting,
                            3 => PaneStatus::Idle,
                            _ => PaneStatus::Busy,
                        };
                        panes.push(agent);
                    }
                }
                let mut app = app_with_panes(panes);
                let base = match section {
                    None => 1,
                    Some(Section::Parked) => 5,
                    Some(Section::Stashed) => 9,
                    _ => unreachable!(),
                };
                app.select_item(TreeItem::Pane(format!("%{base}")));
                let (tx, _rx) = mpsc::channel();
                let pool_size = if has_unread { 1 } else { 3 };
                for member in (1..pool_size).chain(std::iter::once(0)) {
                    app.handle_key(KeyEvent::from(KeyCode::Char('n')), &tx);
                    assert_eq!(
                        app.current_pane().unwrap().pane_id.as_str(),
                        format!("%{}", base + member)
                    );
                    assert_eq!(app.expanded_section, section);
                }
                app.handle_key(KeyEvent::from(KeyCode::Char('N')), &tx);
                assert_eq!(
                    app.current_pane().unwrap().pane_id.as_str(),
                    format!("%{}", base + pool_size - 1)
                );
                app.run_builtin(Builtin::NextUnread, usize::MAX, &tx);
                assert!(app.pending_unread_changes.is_empty());
                assert_eq!(app.expanded_section, section);
            }
        }
    }

    #[test]
    fn attention_motion_without_candidates_keeps_selection() {
        let mut app = app_with_panes(vec![pane("%1", 0)]);
        let (tx, _rx) = mpsc::channel();
        for key in ['n', 'N'] {
            app.handle_key(KeyEvent::from(KeyCode::Char(key)), &tx);
            assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        }
    }

    #[test]
    fn startup_never_restores_or_opens_stashed_agents() {
        for only_stashed in [false, true] {
            let mut stashed = pane("%1", 0);
            stashed.stashed = true;
            stashed.status = PaneStatus::WaitingUnread;
            let mut panes = vec![stashed];
            if !only_stashed {
                panes.push(pane("%2", 1));
            }
            let mut app = app_with_panes(panes);
            app.ui_state.selected_pane_id = "%1".into();
            app.focus_startup_session();
            for _ in 0..2 {
                assert_eq!(app.expanded_section, None);
                assert_eq!(
                    app.current_pane().map(|pane| pane.pane_id.as_str()),
                    if only_stashed { None } else { Some("%2") }
                );
                app.replace_panes(app.panes.values().cloned().collect());
            }
        }
    }

    #[test]
    fn projects_startup_skips_saved_stashed_checkout() {
        let mut stashed = pane("%1", 0);
        stashed.project_root = "/repo".into();
        stashed.checkout = "/repo".into();
        stashed.stashed = true;
        let mut app = app_with_projects(vec![stashed], &["/repo", "/idle"]);
        app.ui_state.selected_worktree = "/repo".into();
        app.focus_startup_session();
        assert_eq!(app.current_worktree().unwrap().1.path, "/idle");
        assert_eq!(app.expanded_section, Some(Section::Idle));
    }

    #[test]
    fn stashing_selects_next_main_session() {
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1), pane("%3", 2)]);
        app.cursor = app.find_pane_by_id("%2").unwrap();

        assert_eq!(app.toggle_current_stash(), Some(true));
        assert_eq!(
            app.current_pane().map(|pane| pane.pane_id.as_str()),
            Some("%3")
        );
        assert!(app.panes["%2"].stashed);
    }

    #[test]
    fn stashing_sessions_keeps_selection_on_available_session() {
        let busy = parked("%3", 2);
        let other_busy = parked("%4", 3);
        let mut stashed = pane("%5", 4);
        stashed.stashed = true;
        let mut app = app_with_panes(vec![
            pane("%1", 0),
            pane("%2", 1),
            busy,
            other_busy,
            stashed,
        ]);
        let (tx, _rx) = mpsc::channel();
        for (id, section) in [
            ("%2", None),
            ("%3", Some(Section::Parked)),
            ("%4", Some(Section::Parked)),
            ("%1", Some(Section::Stashed)),
        ] {
            app.handle_key(KeyEvent::from(KeyCode::Char('s')), &tx);
            assert_eq!(app.current_pane().unwrap().pane_id.as_str(), id);
            assert_eq!(app.expanded_section, section);
        }
    }

    #[test]
    fn failed_kill_restores_selected_session_inside_parked_section() {
        let busy = parked("%2", 1);
        let mut app = app_with_panes(vec![pane("%1", 0), busy]);
        let (tx, _rx) = mpsc::channel();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &tx);
        app.remove_current_pane();
        app.restore_pending_kill("%2");
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        assert_eq!(app.expanded_section, Some(Section::Parked));
    }

    #[test]
    fn unstashing_returns_agent_to_its_project_and_keeps_selection() {
        let busy = parked("%2", 1);
        let mut stashed = parked("%3", 2);
        stashed.stashed = true;
        let mut app = app_with_panes(vec![pane("%1", 0), busy, stashed]);
        let header = app
            .items
            .iter()
            .position(|item| matches!(item, TreeItem::SectionHeader(Section::Stashed, _)))
            .unwrap();
        app.select_cursor(header, false);
        let (tx, _rx) = mpsc::channel();
        app.handle_key(KeyEvent::from(KeyCode::Char('s')), &tx);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%3");
        assert_eq!(app.expanded_section, None);
        assert_eq!(pane_ids(&app), ["%1", "%3"]);
    }

    fn pane_at(id: &str, order: usize, path: &str, status_changed_secs: i64) -> Pane {
        Pane {
            target: format!("session:1.{order}"),
            path: path.to_string(),
            order,
            status_changed_at: chrono::DateTime::from_timestamp(status_changed_secs, 0),
            park_epoch: chrono::DateTime::from_timestamp(status_changed_secs, 0),
            ..Pane::new(PaneId::parse(id).unwrap())
        }
    }

    fn pane_ids(app: &App) -> Vec<String> {
        app.items
            .iter()
            .filter_map(|it| match it {
                TreeItem::Pane(id) => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn order_stays_fixed_when_status_changes() {
        let mut app = app_with_panes(vec![
            pane_at("%1", 0, "/a", 100),
            pane_at("%2", 1, "/a", 300),
            pane_at("%3", 2, "/b", 500),
        ]);
        assert_eq!(pane_ids(&app), ["%1", "%2", "%3"]);
        app.panes.get_mut("%2").unwrap().status_changed_at =
            chrono::DateTime::from_timestamp(1000, 0);
        app.rebuild_items();
        assert_eq!(pane_ids(&app), ["%1", "%2", "%3"]);
    }

    #[test]
    fn agents_navigation_stops_only_on_agents() {
        let (tx, _rx) = mpsc::channel();
        let mut idle = pane("%1", 0);
        idle.path = "/repo".into();
        idle.project_root = "/repo".into();
        let mut busy = idle.clone();
        busy.pane_id = PaneId::parse("%2").unwrap();
        busy.status = PaneStatus::Busy;
        busy.order = 1;
        let mut stashed = idle.clone();
        stashed.pane_id = PaneId::parse("%3").unwrap();
        stashed.stashed = true;
        stashed.order = 2;
        let mut app = checkout_app(vec![idle, busy, stashed]);
        app.switch_view(View::Agents);
        assert!(
            !app.items
                .iter()
                .any(|item| matches!(item, TreeItem::ProjectHeader(_) | TreeItem::Worktree(_, _)))
        );
        for key in ['j', 'j', 'j', 'k', 'G', 'g', 'g', 'j', '{', '}'] {
            app.handle_key(KeyEvent::from(KeyCode::Char(key)), &tx);
            assert!(app.current_pane().is_some(), "{key}");
        }
    }

    #[test]
    fn view_switch_keeps_agent_focus_and_selects_its_checkout() {
        let (tx, _rx) = mpsc::channel();
        let mut first = pane("%1", 0);
        first.project_root = "/repo".into();
        first.checkout = "/repo".into();
        let mut second = first.clone();
        second.pane_id = PaneId::parse("%2").unwrap();
        second.checkout = "/repo/.worktrees/feature".into();
        second.order = 1;
        let mut app = checkout_app(vec![first, second]);
        app.select_item(TreeItem::Worktree(
            "/repo".into(),
            "/repo/.worktrees/feature".into(),
        ));
        app.handle_key(KeyEvent::from(KeyCode::Tab), &tx);
        app.cursor = app.find_pane_by_id("%2").unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Tab), &tx);
        assert_eq!(app.current_worktree().unwrap().1.branch, "feature");
        assert!(pane_ids(&app).is_empty());
        app.replace_panes(app.panes.values().cloned().collect());
        app.handle_key(KeyEvent::from(KeyCode::BackTab), &tx);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        app.save_state();
        assert_eq!(app.ui_state.selected_pane_id, "%2");
        assert_eq!(app.ui_state.selected_worktree, "/repo/.worktrees/feature");
    }

    #[test]
    fn projects_select_first_matching_agent_including_closed_sections() {
        let mut main = pane("%1", 0);
        main.checkout = "/repo".into();
        main.project_root = "/repo".into();
        let mut feature = pane("%2", 1);
        feature.checkout = "/repo/.worktrees/feature".into();
        feature.project_root = "/repo".into();
        feature.status = PaneStatus::Busy;
        feature.park_epoch = Some(chrono::Utc::now());
        feature.parked_since = feature.park_epoch;
        let mut app = checkout_app(vec![main, feature]);
        app.switch_view(View::Agents);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        app.switch_view(View::Projects);
        app.select_item(TreeItem::Worktree(
            "/repo".into(),
            "/repo/.worktrees/feature".into(),
        ));
        app.switch_view(View::Agents);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        assert_eq!(app.expanded_section, Some(Section::Parked));
        app.switch_view(View::Projects);
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        app.switch_view(View::Agents);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    }

    #[test]
    fn projects_prefer_previous_agent_when_it_matches_selected_scope() {
        let mut first = pane("%1", 0);
        first.checkout = "/repo/.worktrees/feature".into();
        first.project_root = "/repo".into();
        let mut previous = first.clone();
        previous.pane_id = PaneId::parse("%2").unwrap();
        previous.order = 1;
        previous.stashed = true;
        let mut app = checkout_app(vec![first, previous]);
        app.hidden_selection = Some(TreeItem::Pane("%2".into()));
        app.select_item(TreeItem::Worktree(
            "/repo".into(),
            "/repo/.worktrees/feature".into(),
        ));
        app.switch_view(View::Agents);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        assert_eq!(app.expanded_section, Some(Section::Stashed));
    }

    #[test]
    fn empty_checkout_keeps_previous_agent() {
        let mut other = pane("%1", 0);
        other.checkout = "/other".into();
        other.project_root = "/other".into();
        let mut feature = pane("%2", 1);
        feature.checkout = "/repo/.worktrees/feature".into();
        feature.project_root = "/repo".into();
        let mut app = checkout_app(vec![other, feature]);
        app.hidden_selection = Some(TreeItem::Pane("%1".into()));
        app.select_item(TreeItem::Worktree(
            "/repo".into(),
            "/repo/.worktrees/feature".into(),
        ));
        app.switch_view(View::Agents);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        app.switch_view(View::Projects);
        app.projects.push(project("/empty"));
        app.ui_state.projects.push("/empty".into());
        app.rebuild_items();
        app.select_item(TreeItem::Worktree("/empty".into(), "/empty".into()));
        app.switch_view(View::Agents);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    }

    #[test]
    fn checkout_focus_waits_for_metadata_without_overriding_navigation() {
        for navigate in [false, true] {
            let mut agent = pane("%1", 0);
            agent.checkout = "/repo-feature".into();
            agent.project_root = "/repo".into();
            let mut app = checkout_app(vec![agent]);
            app.switch_view(View::Agents);
            app.select_item(TreeItem::Pane("%1".into()));
            app.switch_view(View::Projects);
            if navigate {
                app.select_item(TreeItem::Worktree(
                    "/repo".into(),
                    "/repo/.worktrees/feature".into(),
                ));
            }
            app.projects[0].worktrees.push(CachedWorktree {
                path: "/repo-feature".into(),
                branch: "late".into(),
                ..Default::default()
            });
            app.replace_panes(app.panes.values().cloned().collect());
            let expected = if navigate { "feature" } else { "late" };
            assert_eq!(app.current_worktree().unwrap().1.branch, expected);
            app.replace_panes(app.panes.values().cloned().collect());
            assert_eq!(app.current_worktree().unwrap().1.branch, expected);
        }
    }

    #[test]
    fn startup_uses_projects_only_when_no_agents_exist() {
        let mut app = app_with_projects(Vec::new(), &["/repo"]);
        app.view = View::Agents;
        app.view_initialized = false;
        app.items.clear();
        app.replace_panes(Vec::new());
        assert_eq!(app.view, View::Projects);
        let mut agent = pane("%1", 0);
        agent.project_root = "/repo".into();
        app.replace_panes(vec![agent.clone()]);
        assert_eq!(app.view, View::Projects);
        app.view_initialized = false;
        app.items.clear();
        app.replace_panes(vec![agent]);
        assert_eq!(app.view, View::Agents);
        assert!(app.current_pane().is_some());
    }

    fn project(root: &str) -> CachedProject {
        CachedProject {
            root: root.to_string(),
            short: root.rsplit('/').next().unwrap().to_string(),
            worktrees: vec![CachedWorktree {
                path: root.to_string(),
                branch: "main".to_string(),
                ahead: 1,
                ..Default::default()
            }],
        }
    }

    fn app_with_projects(panes: Vec<Pane>, roots: &[&str]) -> App {
        let mut app = app_with_panes(panes);
        app.projects = roots.iter().map(|root| project(root)).collect();
        app.ui_state.projects = roots.iter().map(|root| (*root).to_string()).collect();
        app.view = View::Projects;
        app.view_initialized = true;
        app.rebuild_items();
        app.select_cursor(first_pane(&app.items).unwrap_or(0), false);
        app
    }

    fn project_roots(app: &App) -> Vec<String> {
        let mut roots: Vec<_> = app
            .items
            .iter()
            .filter_map(|item| match item {
                TreeItem::Worktree(root, _) => Some(root.clone()),
                _ => None,
            })
            .collect();
        roots.dedup();
        roots
    }

    #[test]
    fn projects_without_sessions_stay_listed_and_selectable() {
        let mut busy = pane("%1", 1);
        busy.project_root = "/repo/a".to_string();
        let mut app = app_with_projects(vec![busy], &["/repo/a", "/repo/b", "/repo/c"]);
        assert_eq!(project_roots(&app), ["/repo/a", "/repo/b", "/repo/c"]);
        assert!(pane_ids(&app).is_empty());
        app.select_item(TreeItem::Worktree("/repo/b".into(), "/repo/b".into()));
        assert_eq!(
            app.action_target(Checkout::Selected).unwrap().path,
            "/repo/b"
        );
        app.select_cursor(next_pane(&app.items, app.cursor), false);
        assert_eq!(app.current_worktree().unwrap().1.path, "/repo/c");
    }

    #[test]
    fn project_selection_survives_snapshot_updates() {
        let mut app = app_with_projects(Vec::new(), &["/repo/a", "/repo/b"]);
        app.select_item(TreeItem::Worktree("/repo/b".into(), "/repo/b".into()));
        assert_eq!(app.current_worktree().unwrap().0.root, "/repo/b");
        app.projects[1].worktrees[0].dirty = true;
        app.replace_panes(Vec::new());
        assert_eq!(app.current_worktree().unwrap().0.root, "/repo/b");
    }

    #[test]
    fn forgetting_a_project_removes_it_and_persists() {
        let mut app = app_with_projects(Vec::new(), &["/repo/a", "/repo/b"]);
        assert!(app.forget_current_project());
        assert_eq!(project_roots(&app), ["/repo/b"]);
        assert_eq!(app.ui_state.projects, ["/repo/b"]);
        assert_eq!(app.current_worktree().unwrap().0.root, "/repo/b");
        assert!(!app.pending_forgotten.contains(&"/repo/a".to_string()));
        assert!(app.forget_current_project());
        assert!(project_roots(&app).is_empty());
        assert!(!app.forget_current_project());
    }

    fn checkout_app(panes: Vec<Pane>) -> App {
        use CachedWorktree;
        let mut app = app_with_projects(panes, &["/repo"]);
        app.projects[0].worktrees = vec![
            CachedWorktree {
                path: "/repo".into(),
                branch: "main".into(),
                ..CachedWorktree::default()
            },
            CachedWorktree {
                path: "/repo/.worktrees/feature".into(),
                branch: "feature".into(),
                dirty: true,
                ..CachedWorktree::default()
            },
        ];
        app.rebuild_items();
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        app
    }

    #[test]
    fn checkout_rows_target_directories_without_listing_agents() {
        let mut agent = pane("%1", 0);
        agent.project_root = "/repo".into();
        agent.checkout = "/repo/.worktrees/feature".into();
        agent.git_branch = "feature".into();
        let mut app = checkout_app(vec![agent]);
        assert!(app.find_pane_by_id("%1").is_none());
        assert!(pane_ids(&app).is_empty());
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        assert_eq!(app.action_target(Checkout::Selected).unwrap().path, "/repo");
        app.select_item(TreeItem::Worktree(
            "/repo".into(),
            "/repo/.worktrees/feature".into(),
        ));
        let target = app.action_target(Checkout::Selected).unwrap();
        assert_eq!(
            (
                target.path.as_str(),
                target.root.as_str(),
                target.branch.as_str()
            ),
            ("/repo/.worktrees/feature", "/repo", "feature")
        );
        app.switch_view(View::Agents);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(
            app.action_target(Checkout::Selected).unwrap().path,
            "/repo/.worktrees/feature"
        );
        app.switch_view(View::Projects);
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        assert!(!app.forget_current_project());
    }

    #[test]
    fn checkout_selection_survives_refresh_and_agent_exit() {
        let mut app = checkout_app(Vec::new());
        app.select_item(TreeItem::Worktree(
            "/repo".into(),
            "/repo/.worktrees/feature".into(),
        ));
        app.refresh_items();
        assert_eq!(app.current_worktree().unwrap().1.branch, "feature");
        app.save_state();
        app.focus_startup_session();
        assert_eq!(app.current_worktree().unwrap().1.branch, "feature");
        let mut agent = pane("%1", 0);
        agent.checkout = "/repo/.worktrees/feature".into();
        agent.project_root = "/repo".into();
        app.replace_panes(vec![agent]);
        app.replace_panes(Vec::new());
        assert_eq!(app.current_worktree().unwrap().1.branch, "feature");
        app.projects[0].worktrees.pop();
        app.replace_panes(Vec::new());
        assert_eq!(app.current_worktree().unwrap().1.path, "/repo");
    }

    #[test]
    fn pending_sequence_shows_what_can_follow_and_esc_cancels_it() {
        let (tx, _rx) = mpsc::channel();
        let mut app = checkout_app(Vec::new());
        let config: Config = toml::from_str(
            "[actions.\"<space>gd\"]\ncmd = \"smelt diff\"\ndescription = \"review changes\"\n\
             [actions.\"<space>fF\"]\ncmd = \"smelt files\"\ndescription = \"find in main\"\n\
             [actions.\"<space>ff\"]\ncmd = \"smelt files\"\ndescription = \"find files\"\n",
        )
        .unwrap();
        app.keymap = Keymap::new(&config).unwrap();
        let space = KeyEvent::from(KeyCode::Char(' '));
        let screen = |app: &mut App| -> Vec<String> {
            let mut grid = smelt_term::grid::Grid::new(50, 12);
            render_preview(&mut grid.slice_mut(Rect::new(0, 0, 50, 12)), app);
            (0..12)
                .map(|row| {
                    (0..50)
                        .map(|col| grid.cell(col, row).symbol.as_str())
                        .collect::<String>()
                        .trim_end()
                        .to_string()
                })
                .collect()
        };
        assert!(
            !screen(&mut app)
                .iter()
                .any(|row| row.contains("find files"))
        );
        assert!(matches!(app.handle_key(space, &tx), Action::Redraw));
        let rows = screen(&mut app);
        assert!(rows[8].starts_with("─ <space>… ─"), "{rows:#?}");
        assert_eq!(rows[9], "  ff  find files");
        assert_eq!(rows[10], "  fF  find in main");
        assert_eq!(rows[11], "  gd  review changes");
        let esc = KeyEvent::from(KeyCode::Esc);
        assert!(matches!(app.handle_key(esc, &tx), Action::Redraw));
        assert!(app.pending.is_empty());
        assert!(
            !screen(&mut app)
                .iter()
                .any(|row| row.contains("find files"))
        );
        // A count is given up the same way; then Esc quits.
        app.handle_key(KeyEvent::from(KeyCode::Char('3')), &tx);
        assert!(matches!(app.handle_key(esc, &tx), Action::Redraw));
        assert_eq!(app.count, 0);
        assert!(matches!(app.handle_key(esc, &tx), Action::Quit));
    }

    #[test]
    fn dd_asks_before_deleting_the_selected_worktree() {
        let (tx, _rx) = mpsc::channel();
        let feature = TreeItem::Worktree("/repo".into(), "/repo/.worktrees/feature".into());
        let mut agent = pane("%1", 0);
        agent.project_root = "/repo".into();
        agent.checkout = "/repo/.worktrees/feature".into();
        let mut app = checkout_app(vec![agent]);
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        let dd = |app: &mut App| {
            let d = KeyEvent::from(KeyCode::Char('d'));
            app.handle_key(d, &tx);
            app.handle_key(d, &tx)
        };
        // The main checkout of a project with agents has nothing to remove.
        dd(&mut app);
        assert!(app.confirmation.is_none());
        assert_eq!(project_roots(&app), ["/repo"]);
        app.select_item(feature.clone());
        let d = KeyEvent::from(KeyCode::Char('d'));
        // The first press only waits for the rest, and shows what can follow.
        assert!(matches!(app.handle_key(d, &tx), Action::Redraw));
        assert!(app.confirmation.is_none());
        assert!(matches!(app.handle_key(d, &tx), Action::Redraw));
        let (action, target) = app.confirmation.as_ref().unwrap();
        assert_eq!(action.description, "delete worktree");
        assert_eq!(target.path, "/repo/.worktrees/feature");
        let mut grid = smelt_term::grid::Grid::new(60, 12);
        render_preview(&mut grid.slice_mut(Rect::new(0, 0, 60, 12)), &mut app);
        let text: String = (0..12)
            .flat_map(|row| (0..60).map(move |col| (col, row)))
            .map(|(col, row)| grid.cell(col, row).symbol.as_str())
            .collect();
        assert!(text.contains("delete worktree?"));
        assert!(text.contains("! uncommitted changes"));
        assert!(text.contains("! stops 1 agent"));
        app.handle_key(KeyEvent::from(KeyCode::Esc), &tx);
        assert!(app.confirmation.is_none());
        assert!(app.panes.contains_key("%1"));
        assert_eq!(app.items[app.cursor], feature);
        // A key that breaks the sequence runs on its own.
        app.handle_key(d, &tx);
        app.handle_key(KeyEvent::from(KeyCode::Char('k')), &tx);
        assert!(app.confirmation.is_none());
        assert_eq!(app.current_worktree().unwrap().1.path, "/repo");
    }

    #[test]
    fn dd_on_a_main_checkout_forgets_a_project_without_agents() {
        let (tx, _rx) = mpsc::channel();
        let mut app = checkout_app(Vec::new());
        let d = KeyEvent::from(KeyCode::Char('d'));
        app.handle_key(d, &tx);
        assert!(matches!(app.handle_key(d, &tx), Action::Redraw));
        assert!(app.confirmation.is_none());
        assert!(project_roots(&app).is_empty());
        assert!(app.ui_state.projects.is_empty());
    }

    #[test]
    fn new_agents_start_the_agent_their_project_uses() {
        let agent = |id: &str, order, root: &str, provider: &str| Pane {
            project_root: root.into(),
            checkout: root.into(),
            provider: provider.into(),
            ..pane(id, order)
        };
        let mut app = app_with_panes(vec![
            agent("%1", 0, "/a", "claude"),
            agent("%2", 1, "/a", "smelt"),
            agent("%3", 2, "/a", "smelt"),
            agent("%4", 3, "/b", "codex"),
        ]);
        assert_eq!(app.usual_agent("/a").as_deref(), Some("smelt"));
        assert_eq!(app.usual_agent("/b").as_deref(), Some("codex"));
        // A project without agents uses the agent most used anywhere.
        assert_eq!(app.usual_agent("/new").as_deref(), Some("smelt"));
        app.select_item(TreeItem::Pane("%1".into()));
        assert_eq!(
            app.action_target(Checkout::Selected)
                .unwrap()
                .agent
                .as_deref(),
            Some("claude")
        );
        app.panes.clear();
        assert_eq!(app.usual_agent("/a"), None);
    }

    #[test]
    fn linked_only_actions_do_not_run_on_the_main_checkout() {
        let (tx, _rx) = mpsc::channel();
        let mut app = checkout_app(Vec::new());
        let mut config = Config::default();
        config.actions.insert(
            "x".into(),
            crate::config::ActionConfig {
                cmd: "git worktree remove {path}".into(),
                mode: ActionMode::Run,
                description: Some("delete worktree".into()),
                confirm: true,
                linked_only: true,
                ..Default::default()
            },
        );
        app.keymap = Keymap::new(&config).unwrap();
        let x = KeyEvent::from(KeyCode::Char('x'));
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        assert!(matches!(app.handle_key(x, &tx), Action::None));
        assert!(app.confirmation.is_none());
        app.select_item(TreeItem::Worktree(
            "/repo".into(),
            "/repo/.worktrees/feature".into(),
        ));
        app.handle_key(x, &tx);
        assert!(app.confirmation.is_some());
    }

    #[test]
    fn agents_and_terminals_open_in_the_selected_checkout_or_shifted_in_main() {
        let (tx, _rx) = mpsc::channel();
        let key = |ch| KeyEvent::from(KeyCode::Char(ch));
        let mut feature = pane("%1", 0);
        feature.project_root = "/repo".into();
        feature.checkout = "/repo/.worktrees/feature".into();
        let mut second = feature.clone();
        second.pane_id = PaneId::parse("%2").unwrap();
        second.order = 1;
        let mut other = pane("%3", 2);
        other.project_root = "/other".into();
        other.checkout = "/other".into();
        let mut app = checkout_app(vec![feature, second, other]);
        app.switch_view(View::Agents);
        app.select_item(TreeItem::Pane("%2".into()));
        assert_eq!(
            app.action_target(Checkout::Selected).unwrap().path,
            "/repo/.worktrees/feature"
        );
        assert_eq!(app.action_target(Checkout::Main).unwrap().path, "/repo");
        for view in [View::Agents, View::Projects] {
            for (ch, mode, checkout) in [
                ('a', ActionMode::Agent, Checkout::Selected),
                ('A', ActionMode::Agent, Checkout::Main),
                ('t', ActionMode::Terminal, Checkout::Selected),
                ('T', ActionMode::Terminal, Checkout::Main),
            ] {
                assert!(
                    matches!(
                        app.keymap.lookup(&[Stroke::char(ch)], view),
                        Lookup::Run(Command::Action(action))
                            if action.mode == mode && action.checkout == checkout
                    ),
                    "{ch} in {view:?}"
                );
            }
        }
        app.handle_key(key('{'), &tx);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        app.handle_key(key('}'), &tx);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%3");
        app.handle_key(key('{'), &tx);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    }

    #[test]
    fn a_checkouts_most_urgent_agent_is_the_one_that_needs_you_most() {
        let mut idle = pane("%1", 0);
        idle.project_root = "/repo".into();
        idle.checkout = "/repo/.worktrees/feature".into();
        let mut waiting = idle.clone();
        waiting.pane_id = PaneId::parse("%2").unwrap();
        waiting.order = 1;
        waiting.status = PaneStatus::Waiting;
        let app = checkout_app(vec![idle, waiting]);
        let urgent = app.most_urgent_agent("/repo", "/repo/.worktrees/feature");
        assert_eq!(urgent.unwrap().pane_id.as_str(), "%2");
        assert!(app.most_urgent_agent("/repo", "/repo").is_none());
    }

    #[test]
    fn checkout_rows_show_their_most_urgent_agent() {
        let mut busy = pane("%1", 0);
        busy.project_root = "/repo".into();
        busy.checkout = "/repo/.worktrees/feature".into();
        busy.status = PaneStatus::Busy;
        let mut unread = busy.clone();
        unread.pane_id = PaneId::parse("%2").unwrap();
        unread.status = PaneStatus::Unread;
        let mut app = checkout_app(vec![busy, unread]);
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        let mut grid = smelt_term::grid::Grid::new(40, 6);
        render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 40, 6)), &mut app);
        let line = |row| {
            (0..40)
                .map(|col| grid.cell(col, row).symbol.as_str())
                .collect::<String>()
        };
        assert!(line(2).starts_with("     main"), "{:?}", line(2));
        assert!(line(3).starts_with("   ● feature"), "{:?}", line(3));
        assert_eq!(
            grid.cell(3, 3).style.fg,
            Some(Color::Rgb {
                r: 155,
                g: 155,
                b: 245
            })
        );
    }

    #[test]
    fn checkouts_without_agents_stay_with_their_project() {
        let checkout = |path: &str| TreeItem::Worktree("/repo".into(), path.into());
        let mut feature = pane("%1", 0);
        feature.project_root = "/repo".into();
        feature.checkout = "/repo/.worktrees/feature".into();
        let mut app = checkout_app(vec![feature]);
        app.projects[0].worktrees.push(CachedWorktree {
            path: "/repo/.worktrees/spike".into(),
            branch: "spike".into(),
            ..Default::default()
        });
        app.rebuild_items();
        assert_eq!(
            app.items,
            [
                TreeItem::ProjectHeader("/repo".into()),
                checkout("/repo"),
                checkout("/repo/.worktrees/feature"),
                checkout("/repo/.worktrees/spike"),
            ]
        );
        app.panes.get_mut("%1").unwrap().stashed = true;
        app.rebuild_items();
        for path in [
            "/repo",
            "/repo/.worktrees/feature",
            "/repo/.worktrees/spike",
        ] {
            assert_eq!(app.item_section(&checkout(path)), Some(Section::Stashed));
        }
        app.panes.clear();
        app.rebuild_items();
        assert_eq!(app.items, [TreeItem::SectionHeader(Section::Idle, 3)]);
    }

    #[test]
    fn removed_checkout_selects_its_project_main_even_when_idle() {
        let mut feature = pane("%1", 0);
        feature.project_root = "/repo".into();
        feature.checkout = "/repo/.worktrees/feature".into();
        let mut other = pane("%2", 1);
        other.project_root = "/other".into();
        other.checkout = "/other".into();
        let mut app = checkout_app(vec![feature, other.clone()]);
        app.projects.push(project("/other"));
        app.select_item(TreeItem::Worktree(
            "/repo".into(),
            "/repo/.worktrees/feature".into(),
        ));
        app.projects[0].worktrees.truncate(1);
        app.replace_panes(vec![other]);
        assert_eq!(
            app.items[app.cursor],
            TreeItem::Worktree("/repo".into(), "/repo".into())
        );
        assert_eq!(app.expanded_section, Some(Section::Idle));
    }

    #[test]
    fn running_action_keeps_its_checkout_in_place_until_done() {
        let feature = TreeItem::Worktree("/repo".into(), "/repo/.worktrees/feature".into());
        let mut agent = pane("%1", 0);
        agent.project_root = "/repo".into();
        agent.checkout = "/repo/.worktrees/feature".into();
        let mut main = pane("%2", 1);
        main.project_root = "/repo".into();
        main.checkout = "/repo".into();
        let mut app = checkout_app(vec![agent, main]);
        app.projects[0].worktrees.push(CachedWorktree {
            path: "/repo/.worktrees/spike".into(),
            branch: "spike".into(),
            ..Default::default()
        });
        app.select_item(feature.clone());
        let cursor = app.cursor;
        app.running.push(Running {
            root: "/repo".into(),
            path: "/repo/.worktrees/feature".into(),
            section: None,
            description: "delete worktree".into(),
        });
        app.panes.remove("%1");
        app.refresh_items();
        assert_eq!((app.cursor, &app.items[app.cursor]), (cursor, &feature));
        assert!(app.action_target(Checkout::Selected).is_some());
        let mut config = Config::default();
        config.actions.insert(
            "x".into(),
            crate::config::ActionConfig {
                cmd: "true".into(),
                confirm: true,
                ..Default::default()
            },
        );
        app.keymap = Keymap::new(&config).unwrap();
        let (tx, _rx) = mpsc::channel();
        app.handle_key(KeyEvent::from(KeyCode::Char('x')), &tx);
        assert!(app.confirmation.is_none());
        app.projects[0].worktrees.remove(1);
        app.finish_action("/repo", "/repo/.worktrees/feature");
        assert_eq!(
            app.items[app.cursor],
            TreeItem::Worktree("/repo".into(), "/repo/.worktrees/spike".into())
        );
    }

    #[test]
    fn checkout_sections_follow_their_agents() {
        let (tx, _rx) = mpsc::channel();
        let key = |ch| KeyEvent::from(KeyCode::Char(ch));
        let checkout = |path: &str| TreeItem::Worktree("/repo".into(), path.into());
        let mut main = pane("%1", 0);
        main.project_root = "/repo".into();
        main.checkout = "/repo".into();
        let mut feature = pane("%2", 1);
        feature.project_root = "/repo".into();
        feature.checkout = "/repo/.worktrees/feature".into();
        feature.stashed = true;
        let mut app = checkout_app(vec![main, feature]);
        app.projects[0].worktrees.push(CachedWorktree {
            path: "/repo/.worktrees/spike".into(),
            branch: "spike".into(),
            ..Default::default()
        });
        app.select_item(checkout("/repo"));
        assert_eq!(
            app.items,
            [
                TreeItem::ProjectHeader("/repo".into()),
                checkout("/repo"),
                checkout("/repo/.worktrees/spike"),
                TreeItem::SectionSpacer,
                TreeItem::SectionHeader(Section::Stashed, 1),
            ]
        );
        app.handle_key(key('s'), &tx);
        assert!(app.panes["%1"].stashed);
        app.select_item(checkout("/repo/.worktrees/feature"));
        assert_eq!(app.expanded_section, Some(Section::Stashed));
        assert!(app.items.contains(&TreeItem::ProjectHeader("/repo".into())));
        app.handle_key(key('s'), &tx);
        assert!(!app.panes["%2"].stashed);
        assert_eq!(app.items[app.cursor], checkout("/repo/.worktrees/feature"));
        assert_eq!(app.item_section(&app.items[app.cursor]), None);
        app.select_item(checkout("/repo/.worktrees/spike"));
        assert!(matches!(app.handle_key(key('s'), &tx), Action::None));
        for code in [
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::Char('G'),
        ] {
            app.handle_key(KeyEvent::from(code), &tx);
            assert!(app.current_worktree().is_some(), "{code:?}");
        }
    }

    #[test]
    fn checkout_identity_survives_single_and_grouped_layouts() {
        let rows = |app: &mut App| {
            let mut grid = smelt_term::grid::Grid::new(50, 8);
            render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 50, 8)), app);
            (1..5)
                .map(|row| {
                    (0..50)
                        .map(|col| grid.cell(col, row).symbol.as_str())
                        .collect::<String>()
                        .trim()
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        let mut app = app_with_projects(Vec::new(), &["/repo"]);
        let single = rows(&mut app);
        assert!(single[0].starts_with("─ idle (1)"));
        assert!(single[1].starts_with("repo"));
        assert!(single[1].contains("main"));
        assert!(single[2].is_empty());
        assert_eq!(
            app.items,
            [
                TreeItem::SectionHeader(Section::Idle, 1),
                TreeItem::Worktree("/repo".into(), "/repo".into())
            ]
        );
        app.projects[0].worktrees.push(CachedWorktree {
            path: "/repo-feature".into(),
            branch: "feature".into(),
            ..Default::default()
        });
        app.replace_panes(Vec::new());
        assert_eq!(app.items[1], TreeItem::ProjectHeader("/repo".into()));
        let grouped = rows(&mut app);
        assert_eq!(grouped[1], "repo");
        assert!(grouped[2].starts_with("main"));
        assert!(grouped[3].starts_with("feature"));
        assert_eq!(app.current_worktree().unwrap().1.path, "/repo");
        app.projects[0].worktrees.pop();
        app.replace_panes(Vec::new());
        assert_eq!(app.items.len(), 2);
        assert_eq!(app.current_worktree().unwrap().1.path, "/repo");
    }

    #[test]
    fn checkout_preview_lists_agents_changes_and_commits_in_shared_rows() {
        let mut main = pane("%1", 0);
        main.project_root = "/repo".into();
        main.checkout = "/repo".into();
        let mut feature = main.clone();
        feature.pane_id = PaneId::parse("%2").unwrap();
        feature.order = 1;
        feature.checkout = "/repo/.worktrees/feature".into();
        let mut app = checkout_app(vec![main, feature]);
        let feature_path = "/repo/.worktrees/feature";
        let ids: Vec<String> = app
            .checkout_rows("/repo", feature_path)
            .iter()
            .map(|pane| pane.pane_id.to_string())
            .collect();
        assert_eq!(ids, ["%2"]);
        app.select_item(TreeItem::Worktree("/repo".into(), feature_path.into()));
        assert_eq!(
            app.summary_request(),
            Some(summary::Request {
                path: feature_path.into(),
                base: Some("main".into()),
            })
        );
        let commit = |subject: &str| summary::Commit {
            hash: "abc1234".into(),
            subject: subject.into(),
            age: "2 hours ago".into(),
            unpushed: false,
        };
        app.summaries.insert(
            feature_path.into(),
            Summary {
                changes: (0..30)
                    .map(|i| summary::Change {
                        code: " M".into(),
                        path: format!("src/file {i}.rs"),
                    })
                    .collect(),
                change_stat: Some(summary::Stat {
                    files: 30,
                    insertions: 40,
                    deletions: 2,
                }),
                commits: vec![commit("third"), commit("second"), commit("first")],
                commit_count: 3,
                commit_stat: None,
            },
        );

        let mut grid = smelt_term::grid::Grid::new(100, 20);
        render_preview(&mut grid.slice_mut(Rect::new(0, 0, 100, 20)), &mut app);
        let rows: Vec<String> = (0..20)
            .map(|row| {
                (0..100)
                    .map(|col| grid.cell(col, row).symbol.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        let text = rows.join("\n");
        assert!(rows[3].is_empty(), "{text}");
        let at = |heading: &str| rows.iter().position(|row| row.starts_with(heading));
        let agents = at("  Agents").expect(&text);
        assert!(
            rows[agents + 1].contains(&pane_label(&app.panes["%2"])),
            "{text}"
        );
        let changes = at("  Changes").expect(&text);
        assert_eq!(changes, agents + 3, "{text}");
        assert_eq!(rows[changes], "  Changes  30 files  +40 −2", "{text}");
        assert_eq!(rows[changes + 1], "   M src/file 0.rs", "{text}");
        let commits = at("  Since main").expect(&text);
        assert_eq!(rows[commits], "  Since main  3 commits", "{text}");
        assert_eq!(rows[commits - 2], "  +24 more", "{text}");
        // The commits fit, and the changes take the rows left.
        assert!(rows[19].starts_with("  abc1234 first"), "{text}");
        assert!(rows[19].ends_with("2 hours ago"), "{text}");
        let agent = app.hits.hit(10, agents as u16 + 1).cloned();
        assert!(matches!(agent, Some(Hit::Agent(id)) if id == "%2"));

        // The main checkout lists recent commits and marks the unpushed ones.
        app.select_item(TreeItem::Worktree("/repo".into(), "/repo".into()));
        assert_eq!(app.summary_request().unwrap().base, None);
        app.summaries.insert(
            "/repo".into(),
            Summary {
                commits: vec![
                    summary::Commit {
                        unpushed: true,
                        ..commit("local")
                    },
                    commit("pushed"),
                ],
                commit_count: 1,
                ..Summary::default()
            },
        );
        let mut grid = smelt_term::grid::Grid::new(100, 20);
        render_preview(&mut grid.slice_mut(Rect::new(0, 0, 100, 20)), &mut app);
        let text: Vec<String> = (0..20)
            .map(|row| {
                (0..100)
                    .map(|col| grid.cell(col, row).symbol.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        let at = text
            .iter()
            .position(|row| row.starts_with("  Commits"))
            .unwrap();
        assert_eq!(text[at], "  Commits  ↑1 not pushed");
        assert!(text[at + 1].starts_with("  ↑ abc1234 local"));
        assert!(text[at + 2].starts_with("    abc1234 pushed"));
        assert!(text.contains(&"  Changes  none".to_string()));
    }

    #[test]
    fn non_git_folder_uses_single_row_while_agents_exist() {
        let mut agent = pane("%1", 0);
        agent.checkout = "/notes".into();
        agent.project_root = "/notes".into();
        let mut app = app_with_panes(vec![agent]);
        app.projects = vec![CachedProject {
            root: "/notes".into(),
            short: "notes".into(),
            worktrees: vec![CachedWorktree {
                path: "/notes".into(),
                ..Default::default()
            }],
        }];
        app.switch_view(View::Projects);
        assert_eq!(
            app.items,
            [TreeItem::Worktree("/notes".into(), "/notes".into())]
        );
        assert_eq!(
            app.action_target(Checkout::Selected).unwrap().path,
            "/notes"
        );
        assert!(app.current_worktree().unwrap().1.branch.is_empty());
        let mut grid = smelt_term::grid::Grid::new(100, 12);
        render_preview(&mut grid.slice_mut(Rect::new(0, 0, 100, 12)), &mut app);
        let text: String = (0..100)
            .map(|col| grid.cell(col, 1).symbol.as_str())
            .collect();
        assert!(text.contains("notes  Not a Git repository"));
        app.replace_panes(Vec::new());
        assert!(app.items.is_empty());
    }

    #[test]
    fn actions_run_in_the_selected_checkout_or_its_main() {
        let mut selected = pane("%1", 1);
        selected.checkout = "/repo/a-feature".to_string();
        selected.project_root = "/repo/a".to_string();
        selected.git_branch = "feature".to_string();
        selected.project_branch = "trunk".to_string();
        let mut app = app_with_projects(vec![selected], &["/repo/a", "/repo/b"]);
        app.select_item(TreeItem::Worktree("/repo/b".into(), "/repo/b".into()));
        let target = app.action_target(Checkout::Selected).unwrap();
        assert_eq!(
            (
                target.path.as_str(),
                target.root.as_str(),
                target.branch.as_str()
            ),
            ("/repo/b", "/repo/b", "main")
        );
        app.switch_view(View::Agents);
        let target = app.action_target(Checkout::Selected).unwrap();
        assert_eq!(
            (
                target.path.as_str(),
                target.root.as_str(),
                target.branch.as_str()
            ),
            ("/repo/a-feature", "/repo/a", "feature")
        );
        // Main's branch comes from the project cache, as on its own row.
        let main = app.action_target(Checkout::Main).unwrap();
        assert_eq!(
            (main.path.as_str(), main.root.as_str(), main.branch.as_str()),
            ("/repo/a", "/repo/a", "main")
        );
        assert_eq!(main.session, target.session);
        app.switch_view(View::Projects);
        app.select_item(TreeItem::Worktree("/repo/a".into(), "/repo/a".into()));
        assert_eq!(
            app.action_target(Checkout::Selected).unwrap().path,
            "/repo/a"
        );
    }

    #[test]
    fn pointer_motion_preserves_selection_and_preview() {
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
        let mut surface = Surface::new(120, 24);
        app.resize(120, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        let mouse = MouseEvent {
            kind: MouseEventKind::Moved,
            column: 4,
            row: app.find_pane_by_id("%2").unwrap() as u16 + 1,
            modifiers: KeyModifiers::NONE,
        };
        let generation = app.preview_gen;
        assert!(matches!(
            app.handle_mouse(&mut surface, mouse),
            Action::None
        ));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(app.preview_gen, generation);
        assert!(matches!(
            app.handle_mouse(&mut surface, mouse),
            Action::None
        ));
        assert_eq!(app.preview_gen, generation);
        assert!(matches!(
            app.handle_mouse(
                &mut surface,
                MouseEvent {
                    column: 80,
                    ..mouse
                }
            ),
            Action::None
        ));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    }

    #[test]
    fn completed_rows_keep_checkmark_when_read() {
        for status in [PaneStatus::Unread, PaneStatus::Idle] {
            let mut completed = pane("%1", 0);
            completed.status = status;
            completed.completed = true;
            let app = app_with_panes(vec![completed]);
            let mut grid = smelt_term::grid::Grid::new(40, 1);
            render_pane_row(
                &mut grid.slice_mut(Rect::new(0, 0, 40, 1)),
                0,
                40,
                &app.panes["%1"],
                false,
                &app,
            );
            assert_eq!(grid.cell(3, 0).symbol.as_str(), "✓");
        }
    }

    #[test]
    fn working_rows_use_provider_and_busy_status_colors() {
        let mut busy = pane("%1", 0);
        busy.status = PaneStatus::Busy;
        busy.provider = "smelt".into();
        let app = app_with_panes(vec![busy]);
        let busy = &app.panes["%1"];
        let mut grid = smelt_term::grid::Grid::new(40, 1);
        render_pane_row(
            &mut grid.slice_mut(Rect::new(0, 0, 40, 1)),
            0,
            40,
            busy,
            false,
            &app,
        );
        assert_eq!(
            grid.cell(3, 0).style.fg,
            Some(Color::Rgb {
                r: 217,
                g: 119,
                b: 6
            })
        );
        assert_eq!(grid.cell(5, 0).style.fg, provider_style("smelt").fg);
    }

    #[test]
    fn pointer_motion_during_resize_preserves_session_selection() {
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
        let mut surface = Surface::new(120, 24);
        app.resize(120, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.sidebar_width(),
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(
            app.handle_mouse(&mut surface, mouse),
            Action::Redraw
        ));
        assert!(surface.active_split().is_some());
        assert!(matches!(
            app.handle_mouse(
                &mut surface,
                MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: 4,
                    row: app.find_pane_by_id("%2").unwrap() as u16 + 1,
                    ..mouse
                }
            ),
            Action::None
        ));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    }

    #[test]
    fn title_clicks_toggle_sections_and_select_first_session() {
        let busy = parked("%2", 1);
        let mut stashed = pane("%3", 2);
        stashed.stashed = true;
        let mut app = app_with_panes(vec![pane("%1", 0), busy, stashed]);
        let mut surface = Surface::new(120, 24);
        app.resize(120, 24);
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        let header = app
            .items
            .iter()
            .position(|item| matches!(item, TreeItem::SectionHeader(Section::Stashed, _)))
            .unwrap();
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: header as u16 + 1,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(
            app.handle_mouse(
                &mut surface,
                MouseEvent {
                    kind: MouseEventKind::Moved,
                    ..mouse
                }
            ),
            Action::None
        ));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert!(matches!(
            app.handle_mouse(&mut surface, mouse),
            Action::Redraw
        ));
        assert_eq!(app.expanded_section, Some(Section::Stashed));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%3");
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        assert!(matches!(
            app.handle_mouse(&mut surface, mouse),
            Action::Redraw
        ));
        assert_eq!(app.expanded_section, None);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        render(&mut surface, &mut app, &mut Vec::new()).unwrap();
        let busy_row = app
            .items
            .iter()
            .position(|item| matches!(item, TreeItem::SectionHeader(Section::Parked, _)))
            .unwrap() as u16;
        assert!(matches!(
            app.handle_mouse(
                &mut surface,
                MouseEvent {
                    row: busy_row + 1,
                    ..mouse
                }
            ),
            Action::Redraw
        ));
        assert_eq!(app.expanded_section, Some(Section::Parked));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        assert_eq!(pane_ids(&app), ["%1", "%2"]);
    }

    fn click_title(app: &mut App, section: Section) {
        let mut surface = Surface::new(120, 24);
        app.resize(120, 24);
        render(&mut surface, app, &mut Vec::new()).unwrap();
        let row = app
            .items
            .iter()
            .position(|item| matches!(item, TreeItem::SectionHeader(found, _) if *found == section))
            .unwrap();
        assert!(matches!(
            app.handle_mouse(
                &mut surface,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 4,
                    row: row as u16 + 1,
                    modifiers: KeyModifiers::NONE,
                }
            ),
            Action::Redraw
        ));
    }

    #[test]
    fn collapse_requires_destination_for_mouse_and_keyboard() {
        let (tx, _rx) = mpsc::channel();
        for section in [Section::Parked, Section::Stashed] {
            let mut first = parked("%1", 0);
            first.stashed = section == Section::Stashed;
            let mut second = first.clone();
            second.pane_id = pane("%2", 1).pane_id;
            second.order = 1;
            let mut app = app_with_panes(vec![first, second]);
            for key in [
                KeyCode::Char('j'),
                KeyCode::Left,
                KeyCode::Char('h'),
                KeyCode::Char('k'),
            ] {
                app.handle_key(KeyEvent::from(key), &tx);
                assert!(app.current_pane().is_some());
                assert!(app.section_is_expanded(section));
            }
            for _ in 0..3 {
                click_title(&mut app, section);
                assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
                assert!(app.section_is_expanded(section));
            }
        }
    }

    #[test]
    fn collapse_moves_into_other_closed_section() {
        let (tx, _rx) = mpsc::channel();
        let busy = parked("%1", 0);
        let mut stashed = pane("%2", 1);
        stashed.stashed = true;
        let mut app = app_with_panes(vec![busy, stashed]);
        for _ in 0..3 {
            click_title(&mut app, Section::Parked);
            assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
            assert_eq!(app.expanded_section, Some(Section::Stashed));
            assert!(matches!(
                app.handle_key(KeyEvent::from(KeyCode::Left), &tx),
                Action::Redraw
            ));
            assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
            assert_eq!(app.expanded_section, Some(Section::Parked));
        }
    }

    #[test]
    fn parking_ignores_idle_and_stashed_agents() {
        use PaneStatus::{Busy, Idle, Unread};
        for (status, stashed) in [(Idle, false), (Unread, false), (Busy, true)] {
            let mut p = pane_at("%1", 0, "/repo", 100);
            p.status = status;
            p.stashed = stashed;
            let mut app = app_with_panes(vec![p]);
            assert!(matches!(app.toggle_current_parking(), Action::None));
            assert!(app.panes["%1"].parked_since.is_none());
        }
    }

    #[test]
    fn parking_only_session_keeps_it_accessible() {
        let mut p = pane_at("%1", 0, "/repo", 100);
        p.status = PaneStatus::Busy;
        let mut app = app_with_panes(vec![p]);
        assert!(matches!(app.toggle_current_parking(), Action::Redraw));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(app.pane_section(&app.panes["%1"]), Some(Section::Parked));
        assert!(matches!(app.toggle_current_parking(), Action::Redraw));
        assert_eq!(app.pane_section(&app.panes["%1"]), None);
    }

    #[test]
    fn working_agents_stay_in_place_until_parked() {
        for status in [PaneStatus::Busy, PaneStatus::Waiting] {
            let mut p = pane_at("%1", 0, "/repo", 100);
            p.status = status;
            let app = app_with_panes(vec![p]);
            assert_eq!(app.pane_section(&app.panes["%1"]), None);
        }
        let mut p = pane_at("%1", 0, "/repo", 100);
        p.status = PaneStatus::Waiting;
        let mut app = app_with_panes(vec![p]);
        assert!(matches!(app.toggle_current_parking(), Action::Redraw));
        assert_eq!(app.pane_section(&app.panes["%1"]), Some(Section::Parked));
    }

    #[test]
    fn parking_unread_waiting_session_reads_it() {
        let mut p = pane_at("%1", 0, "/repo", 100);
        p.status = PaneStatus::WaitingUnread;
        let epoch = p.park_epoch;
        let mut app = app_with_panes(vec![p]);
        assert!(matches!(app.toggle_current_parking(), Action::Redraw));
        assert_eq!(app.panes["%1"].status, PaneStatus::Waiting);
        assert_eq!(app.ui_state.panes["%1"].read_epoch, epoch);
    }

    #[test]
    fn waiting_rows_use_orange_outline_circle() {
        let mut waiting = pane("%1", 0);
        waiting.status = PaneStatus::Waiting;
        let app = app_with_panes(vec![waiting]);
        let mut grid = smelt_term::grid::Grid::new(40, 1);
        render_pane_row(
            &mut grid.slice_mut(Rect::new(0, 0, 40, 1)),
            0,
            40,
            &app.panes["%1"],
            false,
            &app,
        );
        assert_eq!(grid.cell(3, 0).symbol.as_str(), "○");
        assert_eq!(
            grid.cell(3, 0).style.fg,
            Some(Color::Rgb {
                r: 217,
                g: 119,
                b: 6
            })
        );
    }

    #[test]
    fn saved_parking_expires_even_if_completion_snapshot_was_missed() {
        let mut p = pane_at("%1", 0, "/repo", 100);
        p.status = PaneStatus::Busy;
        let mut app = app_with_panes(vec![p.clone()]);
        app.toggle_current_parking();
        let state = app.ui_state.clone();
        crate::agent::persist::apply_pane_ui_state(&mut p, &state.panes["%1"]);
        assert!(p.parked_since.is_some());
        p.park_epoch = Some(p.park_epoch.unwrap() + chrono::Duration::seconds(1));
        crate::agent::persist::apply_pane_ui_state(&mut p, &state.panes["%1"]);
        assert!(p.parked_since.is_none());
    }

    #[test]
    fn startup_prioritizes_unread_without_marking_it_read() {
        let first = pane_at("%1", 0, "/repo", 200);
        let mut unread = pane_at("%2", 1, "/repo", 100);
        unread.status = PaneStatus::Unread;
        let mut app = app_with_panes(vec![first, unread]);
        app.ui_state.selected_pane_id = "%1".into();
        app.focus_startup_session();
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        assert_eq!(app.panes["%2"].status, PaneStatus::Unread);
        assert!(app.pending_unread_changes.is_empty());
    }

    #[test]
    fn startup_selects_unread_news_then_the_last_selected_agent() {
        for (status, saved, selected) in [
            (PaneStatus::Unread, "%3", "%2"),
            (PaneStatus::WaitingUnread, "%3", "%2"),
            (PaneStatus::Waiting, "%3", "%3"),
            (PaneStatus::Waiting, "%99", "%1"),
            (PaneStatus::Idle, "%3", "%3"),
            (PaneStatus::Idle, "%99", "%1"),
        ] {
            let first = pane_at("%1", 0, "/repo", 300);
            let mut news = pane_at("%2", 1, "/repo", 200);
            news.status = status;
            let last = pane_at("%3", 2, "/repo", 100);
            let mut app = app_with_panes(vec![first, news, last]);
            app.ui_state.selected_pane_id = saved.into();
            app.focus_startup_session();
            assert_eq!(app.current_pane().unwrap().pane_id.as_str(), selected);
        }
    }

    #[test]
    fn startup_unread_selection_excludes_stashed_sessions() {
        let mut deferred = pane_at("%2", 1, "/repo", 300);
        deferred.status = PaneStatus::Unread;
        deferred.stashed = true;
        let mut app = app_with_panes(vec![pane_at("%1", 0, "/repo", 100), deferred]);
        app.focus_startup_session();
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    }

    #[test]
    fn unread_completion_does_not_steal_selection_after_startup() {
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
        let mut completed = pane("%2", 1);
        completed.status = PaneStatus::Unread;
        app.replace_panes(vec![pane("%1", 0), completed]);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    }

    #[test]
    fn first_loaded_snapshot_prioritizes_unread_session() {
        let mut app = app_with_panes(Vec::new());
        let mut unread = pane("%2", 1);
        unread.status = PaneStatus::Unread;
        app.replace_panes(vec![pane("%1", 0), unread]);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    }

    #[test]
    fn first_loaded_snapshot_prioritizes_unread_waiting_session() {
        let mut app = app_with_panes(Vec::new());
        let mut waiting = pane("%2", 1);
        waiting.status = PaneStatus::WaitingUnread;
        let mut read = pane("%3", 2);
        read.status = PaneStatus::Waiting;
        app.replace_panes(vec![pane("%1", 0), waiting, read]);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    }

    #[test]
    fn n_cycles_through_unread_agents_without_reading_them() {
        let (tx, _rx) = mpsc::channel();
        let n = KeyEvent::from(KeyCode::Char('n'));
        let shift_n = KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT);
        let mut panes: Vec<Pane> = (0..5).map(|i| pane(&format!("%{i}"), i)).collect();
        panes[1].status = PaneStatus::Unread;
        panes[3].status = PaneStatus::WaitingUnread;
        panes[4].status = PaneStatus::Unread;
        panes[4].stashed = true;
        let mut app = app_with_panes(panes);
        app.select_item(TreeItem::Pane("%0".into()));
        let selected = |app: &App| app.current_pane().unwrap().pane_id.to_string();
        app.handle_key(n, &tx);
        assert_eq!(selected(&app), "%1");
        app.handle_key(n, &tx);
        assert_eq!(selected(&app), "%3");
        app.handle_key(n, &tx);
        assert_eq!(selected(&app), "%1");
        app.handle_key(shift_n, &tx);
        assert_eq!(selected(&app), "%3");
        assert_eq!(app.panes["%1"].status, PaneStatus::Unread);
        app.mark_all_read();
        assert!(matches!(app.handle_key(n, &tx), Action::None));
        assert_eq!(selected(&app), "%3");
    }

    #[test]
    fn space_and_mark_all_read_toggle_waiting_sessions() {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
        app.panes.get_mut("%1").unwrap().status = PaneStatus::Waiting;
        app.panes.get_mut("%2").unwrap().status = PaneStatus::WaitingUnread;

        app.handle_key(KeyEvent::from(KeyCode::Char(' ')), &tx);
        assert_eq!(app.panes["%1"].status, PaneStatus::WaitingUnread);
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')), &tx);
        assert_eq!(app.panes["%1"].status, PaneStatus::Waiting);

        app.mark_all_read();
        assert_eq!(app.panes["%2"].status, PaneStatus::Waiting);
    }

    #[test]
    fn first_loaded_snapshot_keeps_stashed_agents_closed() {
        let mut app = app_with_panes(Vec::new());
        let mut stashed = pane("%1", 0);
        stashed.stashed = true;
        app.replace_panes(vec![stashed]);
        assert_eq!(app.expanded_section, None);
        assert!(app.current_pane().is_none());
    }

    #[test]
    fn parked_agents_appear_in_collapsed_parked_section() {
        let app = app_with_panes(vec![pane("%1", 0), parked("%2", 1)]);
        assert_eq!(pane_ids(&app), ["%1"]);
        assert_eq!(app.pane_section(&app.panes["%2"]), Some(Section::Parked));
        assert!(
            app.items
                .iter()
                .any(|item| matches!(item, TreeItem::SectionHeader(Section::Parked, 1)))
        );
    }

    #[test]
    fn startup_restores_session_inside_section_before_first_render() {
        for (saved, id, section) in [("%2", "%2", Some(Section::Parked)), ("%3", "%1", None)] {
            let busy = parked("%2", 1);
            let mut stashed = pane("%3", 2);
            stashed.stashed = true;
            let mut app = app_with_panes(vec![pane("%1", 0), busy, stashed]);
            app.ui_state.selected_pane_id = saved.into();
            app.focus_startup_session();
            assert_eq!(app.current_pane().unwrap().pane_id.as_str(), id);
            assert_eq!(app.expanded_section, section);
            assert_eq!(
                pane_ids(&app),
                if section.is_some() {
                    vec!["%1", id]
                } else {
                    vec!["%1"]
                }
            );
            let mut surface = Surface::new(120, 24);
            app.resize(120, 24);
            render(&mut surface, &mut app, &mut Vec::new()).unwrap();
            assert_eq!(app.current_pane().unwrap().pane_id.as_str(), id);
            assert_eq!(app.expanded_section, section);
        }
    }

    #[test]
    fn startup_falls_back_to_first_session_when_saved_session_is_unavailable() {
        let mut app = app_with_panes(vec![pane("%1", 0)]);
        app.ui_state.selected_pane_id = "%99".into();
        app.focus_startup_session();
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    }

    #[test]
    fn startup_expands_only_parked_and_selects_first_session() {
        let busy = parked("%1", 0);
        let app = app_with_panes(vec![busy]);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(app.expanded_section, Some(Section::Parked));
    }

    #[test]
    fn busy_stashed_sessions_remain_in_stash() {
        let mut stashed = pane("%2", 1);
        stashed.status = PaneStatus::Busy;
        stashed.stashed = true;
        let app = app_with_panes(vec![pane("%1", 0), stashed]);
        assert_eq!(app.pane_section(&app.panes["%2"]), Some(Section::Stashed));
        assert_eq!(pane_ids(&app), ["%1"]);
    }

    #[test]
    fn sections_expand_on_entry_and_collapse_on_exit_in_both_directions() {
        let (tx, _rx) = mpsc::channel();
        let working = parked("%2", 1);
        let mut stashed = pane("%3", 2);
        stashed.stashed = true;
        let mut app = app_with_panes(vec![pane("%1", 0), working, stashed]);
        app.cursor = app.find_pane_by_id("%1").unwrap();
        assert_eq!(pane_ids(&app), ["%1"]);
        for (key, id, section) in [
            ('j', "%2", Some(Section::Parked)),
            ('j', "%3", Some(Section::Stashed)),
            ('j', "%1", None),
            ('k', "%3", Some(Section::Stashed)),
            ('k', "%2", Some(Section::Parked)),
            ('k', "%1", None),
        ] {
            app.handle_key(KeyEvent::from(KeyCode::Char(key)), &tx);
            assert_eq!(app.current_pane().unwrap().pane_id.as_str(), id);
            assert_eq!(app.expanded_section, section);
            assert_eq!(pane_ids(&app).len(), if section.is_some() { 2 } else { 1 });
        }
    }

    #[test]
    fn stashed_only_startup_allows_explicit_entry_and_unstash() {
        let (tx, _rx) = mpsc::channel();
        let mut stashed = pane("%1", 0);
        stashed.stashed = true;
        let mut app = app_with_panes(vec![stashed]);
        assert!(app.current_pane().is_none());
        assert_eq!(app.expanded_section, None);
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &tx);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(app.expanded_section, Some(Section::Stashed));
        app.handle_key(KeyEvent::from(KeyCode::Char('s')), &tx);
        assert!(!app.panes["%1"].stashed);
        assert_eq!(app.expanded_section, None);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(pane_ids(&app), ["%1"]);
    }

    #[test]
    fn selected_agent_stays_in_place_when_it_starts_working() {
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
        let mut busy = pane("%1", 0);
        busy.status = PaneStatus::Busy;
        app.replace_panes(vec![busy, pane("%2", 1)]);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(app.expanded_section, None);
        assert_eq!(pane_ids(&app), ["%1", "%2"]);
    }

    #[test]
    fn completed_parked_session_returns_to_main_list() {
        let mut working = parked("%2", 1);
        let mut app = app_with_panes(vec![pane("%1", 0), working.clone()]);
        app.cursor = app.find_pane_by_id("%1").unwrap();
        let (tx, _rx) = mpsc::channel();
        app.handle_key(KeyEvent::from(KeyCode::Char('j')), &tx);
        assert_eq!(
            app.pane_section(app.current_pane().unwrap()),
            Some(Section::Parked)
        );
        working.status = PaneStatus::Unread;
        app.replace_panes(vec![pane("%1", 0), working]);
        assert_eq!(app.pane_section(&app.panes["%2"]), None);
        assert_eq!(app.panes["%2"].status, PaneStatus::Unread);
        assert_eq!(app.expanded_section, None);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        assert_eq!(pane_ids(&app), ["%1", "%2"]);
    }

    #[test]
    fn mark_all_read_clears_unread_and_leaves_busy_untouched() {
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
        app.panes.get_mut("%1").unwrap().status = PaneStatus::Unread;
        app.panes.get_mut("%2").unwrap().status = PaneStatus::Busy;

        app.mark_all_read();

        assert_eq!(app.panes["%1"].status, PaneStatus::Idle);
        assert_eq!(app.panes["%2"].status, PaneStatus::Busy);
    }

    #[test]
    fn space_toggles_idle_and_unread_but_not_busy() {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_panes(vec![pane("%1", 0)]);
        app.cursor = app.find_pane_by_id("%1").unwrap();

        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        assert_eq!(app.panes["%1"].status, PaneStatus::Unread);
        assert!(app.ui_state.panes["%1"].forced_unread);
        assert!(app.pending_unread_changes.is_empty());

        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        assert_eq!(app.panes["%1"].status, PaneStatus::Idle);
        assert!(!app.ui_state.panes["%1"].forced_unread);
        assert_eq!(
            app.ui_state.panes["%1"].read_content_hash.as_deref(),
            Some("")
        );
        assert!(app.pending_unread_changes.is_empty());

        app.panes.get_mut("%1").unwrap().status = PaneStatus::Busy;
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        assert_eq!(app.panes["%1"].status, PaneStatus::Busy);
    }

    #[test]
    fn emacs_navigation_matches_vim_motions() {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1), pane("%3", 2)]);
        let cur = |app: &App| app.current_pane().map(|p| p.pane_id.to_string());

        app.cursor = app.find_pane_by_id("%1").unwrap();

        // C-n moves down like j.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(cur(&app).as_deref(), Some("%2"));

        // C-p moves up like k.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(cur(&app).as_deref(), Some("%1"));

        // M-> jumps to the last session like G.
        app.handle_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::ALT), &tx);
        assert_eq!(cur(&app).as_deref(), Some("%3"));

        // M-< jumps to the first session like gg.
        app.handle_key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::ALT), &tx);
        assert_eq!(cur(&app).as_deref(), Some("%1"));
    }
}
