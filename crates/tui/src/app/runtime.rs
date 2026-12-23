//! The loop that runs the sidebar: terminal input, the state of every host
//! as this machine's daemon watches it, previews and summaries, and the
//! saves it sends.
//!
//! The list is ephemeral: it runs while a tmux client shows it. With tmux's
//! `focus-events`, the list hears when it loses focus, and it quits when
//! that is because you went to another window or session, so it does not
//! stay behind there.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyEventKind};
use smelt_term::{Surface, TerminalSession};

use agent_mux_config::Config;
use agent_mux_core::host::{Host, HostId};
use agent_mux_core::ipc::{self, LinkState, Places};
use agent_mux_core::pane::PaneKey;
use agent_mux_core::preview::FRAME_INTERVAL;
use agent_mux_core::state::{Snapshot, UiState, load_snapshot, load_ui_state, store_ui_update};
use agent_mux_core::tmux;
use agent_mux_core::workspace::Change as WorkspaceChange;

use super::config_error::run_config_error;
use super::model::CheckoutKey;
use super::reorder::Mover;
use super::sidebar::render;
use super::{App, Effect, FIRST_PREVIEW_WAIT, HostState, LOADING_DELAY};
use crate::cache::ViewState;
use crate::capture::{Frame, Preview, Target as PreviewTarget};
use crate::keymap::Keymap;
use crate::status_line::StatusLine;
use crate::summary::Summaries;

#[derive(Debug)]
pub(super) enum Msg {
    /// The state of a host, as this machine's daemon watches it.
    Watched {
        /// The host's name; empty for this machine.
        host: String,
        link: LinkState,
        snapshot: Option<Snapshot>,
        ui_state: Box<UiState>,
    },
    /// This machine's state from disk, while its daemon cannot be reached.
    PanesLoaded {
        snapshot: Option<Snapshot>,
        ui_state: Box<UiState>,
    },
    PreviewReady,
    SummaryReady,
    PaneKilled {
        key: PaneKey,
        err: Option<String>,
    },
    ActionDone {
        checkout: CheckoutKey,
        err: Option<String>,
        leaves: bool,
    },
    /// The stream of every host's state ended.
    WatchEnded,
    /// A host's tmux moved agents, or could not; see [`Mover::start`].
    Moved {
        host: HostId,
        result: Result<u64, String>,
    },
    /// A host confirmed the marks sent to it, or could not take them.
    UiSaved {
        host: HostId,
        result: Result<UiState, String>,
    },
    /// A host opened or restored a workspace and tmux shows it, at the
    /// pane given when the host named it, or the error.
    Opened(Result<Option<PaneKey>, String>),
    /// The directories a host offers to open.
    Places {
        host: HostId,
        places: Places,
    },
    /// A host could not change a workspace.
    WorkspaceFailed(String),
    DaemonChecked(Option<String>),
    /// The host's status line changed, in a portal session.
    StatusLine(String),
    SearchReady,
    Input(Instant, io::Result<Event>),
}

/// The newest frame of each pane that the loop has not taken yet.
#[derive(Default)]
pub(super) struct LatestPreview {
    frames: Mutex<HashMap<PaneKey, Frame>>,
}

impl LatestPreview {
    /// Keeps `frame` in place of an older one of the same pane. Returns
    /// whether the loop needs waking: it takes every frame at once.
    pub(super) fn replace(&self, key: PaneKey, frame: Frame) -> bool {
        let mut frames = self.frames.lock().unwrap();
        let notify = frames.is_empty();
        frames.insert(key, frame);
        notify
    }

    pub(super) fn take(&self) -> HashMap<PaneKey, Frame> {
        std::mem::take(&mut *self.frames.lock().unwrap())
    }
}

/// Runs the list; `find` starts it in the finder.
pub fn run(find: bool) -> Result<()> {
    let config = Config::load();
    let mut term = TerminalSession::builder()
        .buffer_capacity(128 * 1024)
        .focus_events(true)
        .enter_stdout()?;
    let (w, h) = term.size()?;
    let mut surface = Surface::new(w, h);
    let loaded = config.and_then(|config| {
        let hosts = config
            .hosts()
            .into_iter()
            .map(|host| {
                let color = config.host_color(host.id);
                HostState::new(host, color)
            })
            .collect();
        Ok((Keymap::new(&config)?, hosts))
    });
    let (keymap, hosts) = match loaded {
        Ok(loaded) => loaded,
        Err(err) => {
            let result = run_config_error(&mut surface, term.writer(), &format!("{err:#}"));
            hide();
            return result.map_err(Into::into);
        }
    };

    let mut app = App::new(hosts, keymap, ViewState::load());
    app.restore();
    app.resize(w, h);
    if find {
        app.start_in_finder();
    }
    // Read before the first frame, so the list never moves to make room.
    let status_line = own_pane().as_deref().and_then(StatusLine::of);
    if let Some(status_line) = &status_line {
        app.set_status_line(&status_line.read().unwrap_or_default());
    }
    let result = run_loop(&mut surface, term.writer(), &mut app, status_line);
    hide();
    send_saves(&mut app, None);
    app.save_previews();
    result.map_err(Into::into)
}

/// Sends the queued workspace changes to their hosts. A restored workspace
/// opens at once; a failed change shows its error.
fn send_workspace_changes(app: &mut App, tx: &mpsc::Sender<Msg>) {
    if let Some(place) = app
        .opening
        .as_ref()
        .filter(|_| std::mem::take(&mut app.open_queued))
    {
        let host = app.host(place.host).host.clone();
        let path = place.path.clone();
        let tx = tx.clone();
        thread::spawn(move || {
            let result = ipc::open(&host, &path)
                .and_then(|pane| host.switch_to_pane(&pane).map(|()| pane))
                .map(|id| Some(PaneKey { host: host.id, id }))
                .map_err(|err| format!("{}: {err:#}", host.name));
            let _ = tx.send(Msg::Opened(result));
        });
    }
    if std::mem::take(&mut app.places_wanted) {
        for state in &app.hosts {
            let host = state.host.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                let _ = ipc::places(&host, |places| {
                    let _ = tx.send(Msg::Places {
                        host: host.id,
                        places,
                    });
                });
            });
        }
    }
    for (key, change) in std::mem::take(&mut app.workspace_changes) {
        let host = app.host(key.host).host.clone();
        let tx = tx.clone();
        thread::spawn(move || {
            let restore = change == WorkspaceChange::Restore;
            let result = ipc::change_workspace(&host, &key.name, change)
                .and_then(|pane| match pane.filter(|_| restore) {
                    Some(pane) => host.switch_to_pane(&pane).map(|()| Some(pane)),
                    None => Ok(None),
                })
                .map(|pane| pane.map(|id| PaneKey { host: host.id, id }))
                .map_err(|err| format!("{}: {err:#}", host.name));
            let msg = match (restore, result) {
                (true, result) => Msg::Opened(result),
                (false, Err(err)) => Msg::WorkspaceFailed(err),
                (false, Ok(_)) => return,
            };
            let _ = tx.send(msg);
        });
    }
}

/// Stores what [`App::save_state`] queued. This machine's marks and view go
/// to disk at once. Other hosts answer through `tx`, or, without one, before
/// this returns, so marks made just before quitting still arrive.
pub(super) fn send_saves(app: &mut App, tx: Option<&mpsc::Sender<Msg>>) {
    if std::mem::take(&mut app.view_unsaved) {
        let _ = app.view_state.save();
    }
    let mut waiting = Vec::new();
    for (host, update) in std::mem::take(&mut app.outbox) {
        let host = app.host(host).host.clone();
        if host.is_local() {
            let result = store_ui_update(&update).map_err(|err| format!("{err:#}"));
            app.finish_save(host.id, result);
            continue;
        }
        let tx = tx.cloned();
        waiting.push(thread::spawn(move || {
            let result = ipc::update_ui(&host, &update).map_err(|err| format!("{err:#}"));
            if let Some(tx) = tx {
                let _ = tx.send(Msg::UiSaved {
                    host: host.id,
                    result,
                });
            }
        }));
    }
    if tx.is_none() {
        for thread in waiting {
            let _ = thread.join();
        }
    }
}

fn run_loop<W: Write>(
    surface: &mut Surface,
    writer: &mut W,
    app: &mut App,
    status_line: Option<StatusLine>,
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    app.search_tx = Some(tx.clone());
    let mover_tx = tx.clone();
    app.mover = Some(Mover::start(move |host, result| {
        let _ = mover_tx.send(Msg::Moved { host, result });
    }));
    if let Some(status_line) = status_line {
        let tx = tx.clone();
        status_line.follow(move |line| tx.send(Msg::StatusLine(line)).is_ok());
    }
    let mut dirty = true;
    // Input, and first content in place of a placeholder, draw at once;
    // other updates keep to the frame rate.
    let mut urgent = false;
    // Until when the first frame waits for the live preview; none once it
    // arrived, input came, or the frame was drawn.
    let mut first_frame_hold = Some(Instant::now() + FIRST_PREVIEW_WAIT);
    // The window shows once the first frame is in it.
    let mut revealed = false;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut last_panes = Instant::now() - Duration::from_millis(500);
    let mut panes_pending = false;
    let preview_tx = tx.clone();
    let latest_preview = Arc::new(LatestPreview::default());
    let preview_mailbox = latest_preview.clone();
    let mut preview = Preview::new(move |key, frame| {
        if preview_mailbox.replace(key, frame) {
            let _ = preview_tx.send(Msg::PreviewReady);
        }
    });
    let summary_tx = tx.clone();
    let summaries = Summaries::new(move || {
        let _ = summary_tx.send(Msg::SummaryReady);
    });
    let _input = InputReader::start(tx.clone());
    let mut pending = None;
    let trace = std::env::var_os("AGENT_MUX_FRAME_LOG").and_then(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    let mut key_start = None;

    let mut daemon = agent_mux_core::daemon::Manager::new().map_err(io::Error::other)?;
    let daemon_tx = tx.clone();
    thread::spawn(move || {
        loop {
            let err = daemon
                .ensure_running()
                .and_then(|info| info.check_compatibility(&Host::local()))
                .err()
                .map(|err| format!("{err:#}"));
            if daemon_tx.send(Msg::DaemonChecked(err)).is_err() {
                break;
            }
            thread::sleep(Duration::from_secs(3));
        }
    });
    spawn_watch(&tx);
    let mut watching = false;
    // Whether a client has shown the list. tmux may send focus-out to a
    // list no client ever showed, which it did not leave.
    let mut shown = false;

    loop {
        let batch_start = Instant::now();
        for msg in pending.take().into_iter().chain(rx.try_iter()) {
            match msg {
                Msg::Watched {
                    host,
                    link,
                    snapshot,
                    ui_state,
                } => {
                    // A host the daemon knows from a newer config is not listed.
                    let Some(host) = app.host_named(&host) else {
                        continue;
                    };
                    watching = true;
                    dirty |= app.set_link(host, link);
                    // Only a live scan of this machine ends loading; a saved
                    // snapshot may be stale.
                    if host == HostId::LOCAL {
                        dirty |= app.loading_since.take().is_some();
                    }
                    if let Some(snapshot) = snapshot {
                        dirty |= app.apply_snapshot(host, snapshot, *ui_state);
                    }
                }
                Msg::PanesLoaded { snapshot, ui_state } => {
                    panes_pending = false;
                    if let Some(snapshot) = snapshot {
                        dirty |= app.apply_snapshot(HostId::LOCAL, snapshot, *ui_state);
                    }
                }
                Msg::PreviewReady => {
                    for (key, frame) in latest_preview.take() {
                        first_frame_hold = None;
                        if let Some(first) = app.apply_frame(key, frame) {
                            urgent |= first;
                            dirty = true;
                        }
                    }
                }
                Msg::SummaryReady => {
                    if let Some((key, summary)) = summaries.take()
                        && app.summaries.get(&key) != Some(&summary)
                    {
                        urgent |= app.summaries.insert(key, summary).is_none();
                        dirty = true;
                    }
                }
                Msg::PaneKilled { key, err } => {
                    if let Some(err) = err {
                        app.err = Some(err);
                        app.restore_pending_kill(&key);
                    } else if key.host == HostId::LOCAL {
                        spawn_load_panes(&tx);
                        panes_pending = true;
                    }
                    dirty = true;
                }
                Msg::ActionDone {
                    checkout,
                    err,
                    leaves,
                } => {
                    if err.is_none() && leaves {
                        app.save_state();
                        return Ok(());
                    }
                    app.finish_action(&checkout);
                    if err.is_some() {
                        app.err = err;
                    }
                    if checkout.host == HostId::LOCAL {
                        spawn_load_panes(&tx);
                        panes_pending = true;
                    }
                    dirty = true;
                }
                Msg::Opened(result) => {
                    app.restoring = None;
                    app.opening = None;
                    match result {
                        Ok(pane) => {
                            // A pane that runs no agent has no row to start on.
                            if let Some(key) = pane {
                                app.select_opened(&key);
                            }
                            app.save_state();
                            return Ok(());
                        }
                        Err(err) => {
                            app.err = Some(err);
                            dirty = true;
                        }
                    }
                }
                Msg::Places { host, places } => {
                    app.places.insert(host, Arc::new(places));
                    if app.finder.is_some() {
                        app.refresh_items();
                        dirty = true;
                    }
                }
                Msg::WorkspaceFailed(err) => {
                    app.err = Some(err);
                    dirty = true;
                }
                Msg::Moved { host, result } => dirty |= app.finish_move(host, result),
                Msg::UiSaved { host, result } => {
                    dirty |= app.finish_save(host, result);
                }
                Msg::StatusLine(line) => dirty |= app.set_status_line(&line),
                Msg::DaemonChecked(err) => {
                    if app.daemon_err != err {
                        app.daemon_err = err;
                        dirty = true;
                    }
                }
                // This machine's list falls back to the saved snapshot
                // until the daemon is back.
                Msg::WatchEnded => watching = false,
                Msg::SearchReady => {
                    if app.finish_search(false) {
                        dirty = true;
                        urgent = true;
                    }
                }
                Msg::Input(received, event) => {
                    let action = match event? {
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            // An error stays until the next key.
                            dirty |= app.err.take().is_some();
                            dirty |= app.cancel_resize(surface);
                            let effect = app.handle_key(key, &tx);
                            if matches!(effect, Effect::Redraw) {
                                key_start.get_or_insert(received);
                            }
                            effect
                        }
                        Event::Mouse(mouse) => app.handle_mouse(surface, mouse),
                        Event::Resize(w, h) => {
                            surface.set_terminal_size(w, h);
                            app.resize(w, h);
                            Effect::Redraw
                        }
                        Event::FocusGained => {
                            shown |= !left();
                            Effect::None
                        }
                        // A list left behind for another window or session quits.
                        Event::FocusLost if shown && left() => Effect::Quit,
                        Event::FocusLost => {
                            app.cancel_resize(surface);
                            Effect::Redraw
                        }
                        _ => Effect::None,
                    };
                    match action {
                        Effect::Quit => return Ok(()),
                        Effect::Redraw => {
                            first_frame_hold = None;
                            dirty = true;
                            urgent = true;
                        }
                        Effect::None => {}
                    }
                }
            }
            // Give rendering a turn even while producers keep the queue nonempty.
            if batch_start.elapsed() >= FRAME_INTERVAL {
                break;
            }
        }

        send_saves(app, Some(&tx));
        send_workspace_changes(app, &tx);

        if !watching && last_panes.elapsed() >= Duration::from_millis(500) && !panes_pending {
            spawn_load_panes(&tx);
            panes_pending = true;
            last_panes = Instant::now();
        }

        preview.select(app.current_pane().map(|pane| PreviewTarget {
            host: app.hosts[usize::from(pane.host.0)].host.clone(),
            pane_id: pane.pane_id.clone(),
            session: pane.session.clone(),
            lines: app.height.max(50) as usize,
            generation: app.preview_gen,
        }));
        summaries.select(app.summary_request());

        for since in app
            .loading_since
            .into_iter()
            .chain(app.preview_missing.as_ref().map(|(_, since)| *since))
        {
            dirty |= last_draw < since + LOADING_DELAY && since.elapsed() >= LOADING_DELAY;
        }
        // Without a selected pane there is no preview to wait for.
        if first_frame_hold
            .is_some_and(|until| Instant::now() >= until || app.current_pane().is_none())
        {
            first_frame_hold = None;
        }
        if first_frame_hold.is_none()
            && ((dirty && (urgent || last_draw.elapsed() >= FRAME_INTERVAL))
                || last_draw.elapsed() >= Duration::from_secs(1))
        {
            let draw = Instant::now();
            render(surface, app, writer)?;
            if let Some(mut log) = trace.as_ref() {
                let elapsed = draw.elapsed();
                let input = key_start.map(|start| start.elapsed()).unwrap_or_default();
                if elapsed.max(input).max(batch_start.elapsed()) >= FRAME_INTERVAL {
                    let _ = writeln!(
                        log,
                        "finder={} input_us={} render_us={} batch_us={}",
                        app.finder.is_some(),
                        input.as_micros(),
                        elapsed.as_micros(),
                        batch_start.elapsed().as_micros()
                    );
                }
            }
            key_start = None;
            if !revealed {
                writer.flush()?;
                reveal();
                revealed = true;
            }
            dirty = false;
            urgent = false;
            last_draw = Instant::now();
        }
        let wait = if let Some(until) = first_frame_hold {
            until.saturating_duration_since(Instant::now())
        } else if dirty {
            FRAME_INTERVAL.saturating_sub(last_draw.elapsed())
        } else {
            Duration::from_millis(250)
        };
        pending = rx.recv_timeout(wait).ok();
    }
}

struct InputReader {
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(super) thread: Option<thread::JoinHandle<()>>,
}

impl InputReader {
    pub(super) fn start(tx: mpsc::Sender<Msg>) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let thread = thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match event::poll(Duration::from_millis(100)) {
                    Ok(false) => continue,
                    Ok(true) => {
                        if tx.send(Msg::Input(Instant::now(), event::read())).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Msg::Input(Instant::now(), Err(err)));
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

/// Streams the state of every host to the loop, from this machine's
/// daemon, and again after the daemon comes back.
fn spawn_watch(tx: &mpsc::Sender<Msg>) {
    let tx = tx.clone();
    thread::spawn(move || {
        loop {
            let _ = watch(&tx);
            if tx.send(Msg::WatchEnded).is_err() {
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

fn watch(tx: &mpsc::Sender<Msg>) -> Result<()> {
    ipc::status()?.check_compatibility(&Host::local())?;
    let mut stream = ipc::Stream::open(&Host::local(), &ipc::Request::Watch)?;
    while let Some(response) = stream.receive()? {
        let ipc::Response::Host {
            host,
            link,
            snapshot,
            ui_state,
        } = response
        else {
            anyhow::bail!("unexpected watch response");
        };
        let _ = tx.send(Msg::Watched {
            host,
            link,
            snapshot,
            ui_state,
        });
    }
    Ok(())
}

/// Loads this machine's state once, for while its daemon cannot be reached.
fn spawn_load_panes(tx: &mpsc::Sender<Msg>) {
    let tx = tx.clone();
    thread::spawn(move || {
        let (snapshot, ui_state) = load_pane_state();
        let _ = tx.send(Msg::PanesLoaded {
            snapshot,
            ui_state: Box::new(ui_state),
        });
    });
}

/// Whether no client shows this process's tmux pane any more: its window is
/// no longer the current one of its session, or no client of the user is
/// on the session. False when tmux cannot tell, or when focus only went to another
/// application.
fn left() -> bool {
    own_pane()
        .and_then(|pane| {
            tmux::local([
                "display-message",
                "-p",
                "-t",
                &pane,
                "#{window_active}",
                ";",
                "list-clients",
                "-t",
                &pane,
                "-F",
                tmux::CLIENT_FORMAT,
            ])
            .ok()
        })
        .is_some_and(|state| hidden(&state))
}

/// Shows the sidebar's own window, once the sidebar has drawn into it.
pub(super) fn reveal() {
    if let Some(pane) = own_window_pane() {
        let _ = tmux::local(["select-window", "-t", &pane]);
    }
}

/// Goes back from the sidebar's own window to the one before it, while the
/// window is still the current one, so it is not seen when the sidebar
/// clears its screen to quit.
fn hide() {
    if let Some(pane) = own_window_pane() {
        let _ = tmux::local([
            "if-shell",
            "-F",
            "-t",
            &pane,
            "#{window_active}",
            &format!("last-window -t {pane}"),
        ]);
    }
}

/// The tmux pane this process runs in.
fn own_pane() -> Option<String> {
    std::env::var("TMUX_PANE")
        .ok()
        .filter(|pane| !pane.is_empty())
}

/// The pane of a sidebar that has a window of its own, opened by
/// [`tmux::open_sidebar`]. A sidebar run in another pane leaves it alone.
fn own_window_pane() -> Option<String> {
    std::env::var_os(tmux::SIDEBAR_WINDOW_ENV).and_then(|_| own_pane())
}

/// Whether `window_active`, then the session's clients, one per line, say
/// that no client shows the window. The list's own preview clients watch
/// other panes, and show nothing.
fn hidden(state: &str) -> bool {
    let mut lines = state.lines();
    match lines.next() {
        Some("1") => !lines
            .filter_map(tmux::Client::parse)
            .any(|client| !client.observer),
        Some(_) => true,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_left_when_inactive_or_only_preview_clients_watch_it() {
        let user = "@client\t0\t1\t\t10";
        let preview = "@client\t1\t0\t\t11";
        assert!(hidden(&format!("0\n{user}\n")));
        assert!(hidden("1\n"));
        assert!(hidden(&format!("1\n{preview}\n")));
        assert!(!hidden(&format!("1\n{preview}\n{user}\n")));
        assert!(!hidden(""));
    }
}
