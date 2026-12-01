//! The loop that runs the sidebar: terminal input, the subscriptions to
//! every host's daemon, previews and summaries, and the saves it sends.
//!
//! The list is ephemeral: it runs while a tmux client shows it. With tmux's
//! `focus-events`, the list hears when it loses focus, and it quits when
//! that is because you went to another window or session, so it does not
//! stay behind there.

use std::io::{self, Write};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyEventKind};
use smelt_term::{Surface, TerminalSession};

use agent_mux_config::Config;
use agent_mux_core::host::{Host, HostId};
use agent_mux_core::ipc::{self, Places};
use agent_mux_core::pane::PaneKey;
use agent_mux_core::state::{Snapshot, UiState, load_snapshot, load_ui_state, update_ui_state};
use agent_mux_core::tmux;
use agent_mux_core::workspace::Change as WorkspaceChange;

use super::config_error::run_config_error;
use super::model::{Capture, CheckoutKey};
use super::sidebar::render;
use super::{App, Effect, FIRST_PREVIEW_WAIT, HostState, LOADING_DELAY};
use crate::cache::{HostCache, ViewState};
use crate::capture::{FRAME_INTERVAL, Preview, Target as PreviewTarget};
use crate::keymap::Keymap;
use crate::summary::Summaries;

#[derive(Debug)]
pub(super) enum Msg {
    PanesLoaded {
        host: HostId,
        snapshot: Option<Snapshot>,
        ui_state: Box<UiState>,
        live: bool,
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
    SubscriptionEnded {
        host: HostId,
        err: Option<String>,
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
    Input(io::Result<Event>),
}

#[derive(Default)]
pub(super) struct LatestPreview {
    pub(super) frame: Mutex<Option<(PreviewTarget, String)>>,
}

impl LatestPreview {
    pub(super) fn replace(&self, target: PreviewTarget, content: String) -> bool {
        let mut frame = self.frame.lock().unwrap();
        let notify = frame.is_none();
        *frame = Some((target, content));
        notify
    }

    pub(super) fn take(&self) -> Option<(PreviewTarget, String)> {
        self.frame.lock().unwrap().take()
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
    let result = run_loop(&mut surface, term.writer(), &mut app);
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
                if let Ok(places) = ipc::places(&host) {
                    let _ = tx.send(Msg::Places {
                        host: host.id,
                        places,
                    });
                }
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
            let result = update_ui_state(|state| update.apply(state))
                .map(|(ui_state, _)| ui_state)
                .map_err(|err| format!("{err:#}"));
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

/// A host's daemon subscription, as the loop keeps it alive.
struct Link {
    pub(super) host: Host,
    subscribed: bool,
    pub(super) pending: bool,
    last_attempt: Instant,
}

impl Link {
    /// How long to wait before subscribing again after the last attempt.
    fn retry_interval(&self) -> Duration {
        if self.host.is_local() {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(5)
        }
    }
}

fn run_loop<W: Write>(surface: &mut Surface, writer: &mut W, app: &mut App) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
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
    let mut links: Vec<Link> = app
        .hosts
        .iter()
        .map(|state| {
            spawn_subscribe_panes(&state.host, &tx);
            Link {
                host: state.host.clone(),
                subscribed: false,
                pending: true,
                last_attempt: Instant::now(),
            }
        })
        .collect();

    loop {
        let batch_start = Instant::now();
        for msg in pending.take().into_iter().chain(rx.try_iter()) {
            match msg {
                Msg::PanesLoaded {
                    host,
                    snapshot,
                    ui_state,
                    live,
                } => {
                    if live {
                        let link = &mut links[usize::from(host.0)];
                        // The host is back, so its portals need not wait to reconnect.
                        if !link.subscribed && !link.host.is_local() {
                            link.host.wake_portals();
                        }
                        // A daemon that just answered can list its directories.
                        if !link.subscribed {
                            app.places_wanted = true;
                        }
                        link.subscribed = true;
                        link.pending = false;
                        dirty |= app.host_mut(host).err.take().is_some();
                        // Only a live scan of this machine ends loading; a
                        // saved snapshot may be stale.
                        if host == HostId::LOCAL {
                            dirty |= app.loading_since.take().is_some();
                        }
                    } else {
                        panes_pending = false;
                    }
                    if let Some(snapshot) = snapshot {
                        dirty |= app.apply_snapshot(host, snapshot, *ui_state);
                    }
                }
                Msg::PreviewReady => {
                    if let Some((target, content)) = latest_preview.take() {
                        first_frame_hold = None;
                        let key = PaneKey {
                            host: target.host.id,
                            id: target.pane_id,
                        };
                        if app.panes.contains_key(&key)
                            && app
                                .previews
                                .get(&key)
                                .is_none_or(|capture| capture.text != content)
                        {
                            urgent |= !app.previews.contains_key(&key);
                            app.previews.insert(key, Capture::new(content));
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
                    app.places.insert(host, places);
                    if app.finder.is_some() {
                        app.refresh_items();
                        dirty = true;
                    }
                }
                Msg::WorkspaceFailed(err) => {
                    app.err = Some(err);
                    dirty = true;
                }
                Msg::UiSaved { host, result } => {
                    dirty |= app.finish_save(host, result);
                }
                Msg::DaemonChecked(err) => {
                    if app.daemon_err != err {
                        app.daemon_err = err;
                        dirty = true;
                    }
                }
                Msg::SubscriptionEnded { host, err } => {
                    let link = &mut links[usize::from(host.0)];
                    link.subscribed = false;
                    link.pending = false;
                    // This machine's list falls back to the saved snapshot.
                    if host != HostId::LOCAL {
                        let state = app.host_mut(host);
                        if state.err != err {
                            state.err = err;
                            dirty = true;
                        }
                    }
                }
                Msg::Input(event) => {
                    let action = match event? {
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            // An error stays until the next key.
                            dirty |= app.err.take().is_some();
                            dirty |= app.cancel_resize(surface);
                            app.handle_key(key, &tx)
                        }
                        Event::Mouse(mouse) => app.handle_mouse(surface, mouse),
                        Event::Resize(w, h) => {
                            surface.set_terminal_size(w, h);
                            app.resize(w, h);
                            Effect::Redraw
                        }
                        // A list left behind for another window or session quits.
                        Event::FocusLost if left() => Effect::Quit,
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

        for link in &mut links {
            if !link.subscribed
                && !link.pending
                && link.last_attempt.elapsed() >= link.retry_interval()
            {
                spawn_subscribe_panes(&link.host, &tx);
                link.pending = true;
                link.last_attempt = Instant::now();
            }
        }

        if !links[0].subscribed
            && last_panes.elapsed() >= Duration::from_millis(500)
            && !panes_pending
        {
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
            render(surface, app, writer)?;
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

fn spawn_subscribe_panes(host: &Host, tx: &mpsc::Sender<Msg>) {
    let host = host.clone();
    let tx = tx.clone();
    thread::spawn(move || {
        let err = subscribe_panes(&host, &tx)
            .err()
            .map(|err| format!("{err:#}"));
        let _ = tx.send(Msg::SubscriptionEnded { host: host.id, err });
    });
}

/// Streams the state of `host`'s daemon to the loop until it ends.
fn subscribe_panes(host: &Host, tx: &mpsc::Sender<Msg>) -> Result<()> {
    ipc::check_compatibility(host)?;
    let mut connection = ipc::Connection::open(host, &ipc::Request::SubscribeFresh)?;
    while let Some(response) = connection.receive()? {
        match response {
            ipc::Response::State {
                snapshot: Some(snapshot),
                ui_state,
            } => {
                if !host.is_local() {
                    let cache = HostCache {
                        snapshot,
                        ui_state: *ui_state,
                    };
                    let _ = cache.save(&host.name);
                    send_panes_loaded(
                        tx,
                        host.id,
                        Some(cache.snapshot),
                        Box::new(cache.ui_state),
                        true,
                    );
                } else {
                    send_panes_loaded(tx, host.id, Some(snapshot), ui_state, true);
                }
            }
            ipc::Response::Error { message } => anyhow::bail!(message),
            _ => anyhow::bail!("unexpected subscription response"),
        }
    }
    Ok(())
}

fn send_panes_loaded(
    tx: &mpsc::Sender<Msg>,
    host: HostId,
    snapshot: Option<Snapshot>,
    ui_state: Box<UiState>,
    live: bool,
) {
    let _ = tx.send(Msg::PanesLoaded {
        host,
        snapshot,
        ui_state,
        live,
    });
}

/// Loads this machine's state once, for while its subscription is down.
fn spawn_load_panes(tx: &mpsc::Sender<Msg>) {
    let tx = tx.clone();
    thread::spawn(move || {
        let (snapshot, ui_state) = load_pane_state();
        send_panes_loaded(&tx, HostId::LOCAL, snapshot, Box::new(ui_state), false);
    });
}

/// Whether no client shows this process's tmux pane any more: its window is
/// no longer the current one of its session, or no client is on the
/// session. False when tmux cannot tell, or when focus only went to another
/// application.
fn left() -> bool {
    own_pane()
        .and_then(|pane| {
            tmux::local([
                "display-message",
                "-p",
                "-t",
                &pane,
                "#{window_active}\t#{session_attached}",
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

/// Whether `window_active` and `session_attached`, separated by a tab, say
/// that no client shows the window.
fn hidden(state: &str) -> bool {
    matches!(state.trim().split_once('\t'), Some((active, attached)) if active == "0" || attached == "0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_left_when_inactive_or_its_session_has_no_client() {
        assert!(hidden("0\t1\n"));
        assert!(hidden("1\t0\n"));
        assert!(!hidden("1\t1\n"));
        assert!(!hidden("1\t2\n"));
        assert!(!hidden(""));
    }
}
