//! The live preview: one tmux control-mode client per host shows the
//! selected pane's session, so its output notifications say when to capture
//! the pane again. A capture also runs each second without output, so a
//! stale session, a missed notification or a dead connection never leaves
//! the preview stale.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agent_mux_core::host::{Host, HostId};
use agent_mux_core::pane::PaneId;

pub(crate) const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
/// The longest time between two captures of the selected pane.
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: Host,
    pub pane_id: PaneId,
    /// The pane's session as last seen, to get its output notifications.
    pub session: String,
    pub lines: usize,
    pub generation: u64,
}

enum Event {
    Select(Option<Target>),
    Output(u64),
    Block(u64, bool, Vec<String>),
    Closed(u64),
    Stop,
}

pub struct Preview {
    tx: mpsc::Sender<Event>,
    worker: Option<JoinHandle<()>>,
    selected: Option<Target>,
}

impl Preview {
    /// Captures the selected pane at most once per `interval`, whenever it
    /// changes and at least once per second, and hands each frame to
    /// `deliver`.
    pub fn new(interval: Duration, deliver: impl Fn(Target, String) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let worker_tx = tx.clone();
        let worker = thread::spawn(move || run(rx, worker_tx, interval, deliver));
        Self {
            tx,
            worker: Some(worker),
            selected: None,
        }
    }

    pub fn select(&mut self, target: Option<Target>) {
        if self.selected != target {
            self.selected = target.clone();
            let _ = self.tx.send(Event::Select(target));
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        let _ = self.tx.send(Event::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Debug)]
enum Phase {
    Disconnected { retry_at: Instant },
    Attaching { deadline: Instant },
    Ready,
    Capturing { target: Target, deadline: Instant },
}

#[derive(Debug)]
enum Action {
    Connect {
        target: Target,
        epoch: u64,
    },
    Capture(Target),
    /// The attach got no reply in time.
    TimedOut(Target),
}

struct Scheduler {
    selected: Option<Target>,
    /// The host the connection runs on. It follows the selected pane's
    /// session there, so only a change of host connects anew.
    host: Option<HostId>,
    epoch: u64,
    phase: Phase,
    dirty: bool,
    interval: Duration,
    next_frame: Instant,
    /// When to capture again without output.
    refresh_at: Instant,
}

impl Scheduler {
    fn new(now: Instant, interval: Duration) -> Self {
        Self {
            selected: None,
            host: None,
            epoch: 0,
            phase: Phase::Disconnected { retry_at: now },
            dirty: false,
            interval,
            next_frame: now,
            refresh_at: now,
        }
    }

    fn select(&mut self, target: Option<Target>, now: Instant) {
        if self.selected == target {
            return;
        }
        if let (Some(host), Some(target)) = (self.host, &target)
            && target.host.id != host
        {
            self.disconnect(now);
        }
        self.selected = target;
        self.dirty = self.selected.is_some();
        if let Phase::Disconnected { retry_at } = &mut self.phase {
            *retry_at = now;
        }
    }

    fn output(&mut self, epoch: u64) {
        if epoch == self.epoch && self.host.is_some() {
            self.dirty = true;
        }
    }

    fn disconnect(&mut self, retry_at: Instant) {
        self.epoch += 1;
        self.host = None;
        self.phase = Phase::Disconnected { retry_at };
    }

    fn closed(&mut self, epoch: u64, now: Instant) {
        if epoch == self.epoch {
            self.disconnect(now + RETRY_INTERVAL);
        }
    }

    fn next_action(&mut self, now: Instant) -> Option<Action> {
        let target = self.selected.as_ref()?;
        match &self.phase {
            Phase::Disconnected { retry_at } if now >= *retry_at => {
                self.epoch += 1;
                self.host = Some(target.host.id);
                self.phase = Phase::Attaching {
                    deadline: now + RESPONSE_TIMEOUT,
                };
                self.dirty = true;
                Some(Action::Connect {
                    target: target.clone(),
                    epoch: self.epoch,
                })
            }
            Phase::Attaching { deadline } if now >= *deadline => {
                let target = target.clone();
                self.disconnect(now + RETRY_INTERVAL);
                Some(Action::TimedOut(target))
            }
            // The connection is dead or stuck. Connect again at once and keep
            // the last frame; a failed attach says so.
            Phase::Capturing { deadline, .. } if now >= *deadline => {
                self.disconnect(now);
                None
            }
            Phase::Ready if now >= self.next_frame && (self.dirty || now >= self.refresh_at) => {
                let target = target.clone();
                self.phase = Phase::Capturing {
                    target: target.clone(),
                    deadline: now + RESPONSE_TIMEOUT,
                };
                self.dirty = false;
                self.next_frame = now + self.interval;
                Some(Action::Capture(target))
            }
            _ => None,
        }
    }

    fn wait(&self, now: Instant) -> Option<Duration> {
        self.selected.as_ref()?;
        let deadline = match &self.phase {
            Phase::Disconnected { retry_at } => *retry_at,
            Phase::Attaching { deadline } | Phase::Capturing { deadline, .. } => *deadline,
            Phase::Ready if self.dirty => self.next_frame,
            Phase::Ready => self.refresh_at.max(self.next_frame),
        };
        Some(deadline.saturating_duration_since(now))
    }

    fn complete(
        &mut self,
        epoch: u64,
        success: bool,
        lines: Vec<String>,
        now: Instant,
    ) -> Option<(Target, String)> {
        if epoch != self.epoch || self.host.is_none() {
            return None;
        }
        match std::mem::replace(&mut self.phase, Phase::Ready) {
            Phase::Attaching { .. } => {
                if success {
                    None
                } else {
                    self.disconnect(now + RETRY_INTERVAL);
                    self.selected.clone().map(|target| {
                        (
                            target,
                            format!("preview reconnecting: {}", lines.join("\n")),
                        )
                    })
                }
            }
            Phase::Capturing { target, .. } => {
                self.refresh_at = now + REFRESH_INTERVAL;
                (self.selected.as_ref() == Some(&target)).then(|| {
                    let content = if success {
                        lines.join("\n")
                    } else {
                        format!("preview unavailable: {}", lines.join("\n"))
                    };
                    (target, content)
                })
            }
            phase => {
                self.phase = phase;
                None
            }
        }
    }
}

/// What a reply from tmux answers. Each line sent holds one command, so
/// tmux gives one reply per line, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Reply {
    Attach,
    Switch,
    Capture,
}

struct Connection {
    epoch: u64,
    child: Child,
    stdin: ChildStdin,
    reader: Option<JoinHandle<()>>,
    output_pending: Arc<AtomicBool>,
    observed: Arc<Mutex<PaneId>>,
    /// The session the client shows, if known.
    session: Option<String>,
    replies: VecDeque<Reply>,
}

impl Connection {
    fn open(target: &Target, epoch: u64, tx: mpsc::Sender<Event>) -> std::io::Result<Self> {
        // `ignore-size` keeps the preview from resizing the session and marks
        // the client as a watcher. It is not `read-only`: tmux often picks the
        // newest client as the target of commands such as `send-keys`, and
        // refuses them when that client is read-only. It attaches to the
        // pane's session at once: in another session, such as the list's
        // own, it would tell that session's panes they lost focus when it
        // leaves.
        let session = format!("={}", target.session);
        let mut child = target
            .host
            .stream(
                "tmux",
                [
                    "-C",
                    "attach-session",
                    "-E",
                    "-f",
                    "ignore-size",
                    "-t",
                    &session,
                ],
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let output_pending = Arc::new(AtomicBool::new(false));
        let pending = output_pending.clone();
        let observed = Arc::new(Mutex::new(target.pane_id.clone()));
        let reader_observed = observed.clone();
        let reader = thread::spawn(move || {
            let mut parser = Parser::default();
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some((success, lines)) = parser.push(&line) {
                    if tx.send(Event::Block(epoch, success, lines)).is_err() {
                        break;
                    }
                } else if !parser.in_block()
                    && invalidates_preview(&line, &reader_observed.lock().unwrap())
                    && !pending.swap(true, Ordering::AcqRel)
                    && tx.send(Event::Output(epoch)).is_err()
                {
                    break;
                }
            }
            let _ = tx.send(Event::Closed(epoch));
        });
        Ok(Self {
            epoch,
            child,
            stdin,
            reader: Some(reader),
            output_pending,
            observed,
            session: Some(target.session.clone()),
            replies: VecDeque::from([Reply::Attach]),
        })
    }

    fn capture(&mut self, target: &Target) -> std::io::Result<()> {
        // Output arriving during capture must schedule another frame.
        self.output_pending.store(false, Ordering::Release);
        let commands = capture_commands(self.session.as_deref(), target);
        self.session = Some(target.session.clone());
        for (reply, command) in commands {
            writeln!(self.stdin, "{command}")?;
            self.replies.push_back(reply);
        }
        self.stdin.flush()
    }
}

/// The control-mode lines that capture `target`, with the reply each gets.
/// When the client shows another session, they first move it to the pane's
/// session, so its output notifications keep the preview current. They
/// switch on their own line: when the session is gone, the capture still
/// runs. They name the session, not the pane, as a pane target would also
/// select its window, which the session's other clients show.
fn capture_commands(shown: Option<&str>, target: &Target) -> Vec<(Reply, String)> {
    let capture = format!(
        "capture-pane -p -e -N -S -{} -t {}",
        target.lines, target.pane_id
    );
    let mut commands = Vec::with_capacity(2);
    if shown != Some(target.session.as_str()) {
        let session = format!("={}", target.session).replace('\'', "'\\''");
        commands.push((Reply::Switch, format!("switch-client -t '{session}'")));
    }
    commands.push((Reply::Capture, capture));
    commands
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn run(
    rx: mpsc::Receiver<Event>,
    tx: mpsc::Sender<Event>,
    interval: Duration,
    deliver: impl Fn(Target, String),
) {
    let mut scheduler = Scheduler::new(Instant::now(), interval);
    let mut connection: Option<Connection> = None;
    loop {
        match scheduler.next_action(Instant::now()) {
            Some(Action::Connect { target, epoch }) => {
                match Connection::open(&target, epoch, tx.clone()) {
                    Ok(client) => connection = Some(client),
                    Err(err) => {
                        scheduler.closed(epoch, Instant::now());
                        deliver(target, format!("preview reconnecting: {err}"));
                    }
                }
            }
            Some(Action::Capture(target)) => {
                let captured = connection
                    .as_mut()
                    .expect("connected preview")
                    .capture(&target);
                if captured.is_err() {
                    scheduler.closed(scheduler.epoch, Instant::now());
                }
            }
            Some(Action::TimedOut(target)) => {
                deliver(
                    target,
                    "preview reconnecting: tmux response timed out".into(),
                );
            }
            None => {}
        }
        if scheduler.host.is_none() {
            connection = None;
        }
        let event = match scheduler.wait(Instant::now()) {
            Some(timeout) => rx.recv_timeout(timeout),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match event {
            Ok(Event::Select(target)) => {
                scheduler.select(target, Instant::now());
                if let (Some(client), Some(target)) = (&connection, &scheduler.selected) {
                    *client.observed.lock().unwrap() = target.pane_id.clone();
                }
            }
            Ok(Event::Output(epoch)) => scheduler.output(epoch),
            Ok(Event::Block(epoch, success, lines)) => {
                let Some(client) = connection.as_mut().filter(|client| client.epoch == epoch)
                else {
                    continue;
                };
                if client.replies.pop_front() == Some(Reply::Switch) {
                    // The client stays where it was; the next capture tries again.
                    if !success {
                        client.session = None;
                    }
                } else if let Some((target, content)) =
                    scheduler.complete(epoch, success, lines, Instant::now())
                {
                    deliver(target, content);
                }
            }
            Ok(Event::Closed(epoch)) => scheduler.closed(epoch, Instant::now()),
            Ok(Event::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if scheduler.host.is_none() {
            connection = None;
        }
    }
}

fn invalidates_preview(line: &str, selected: &PaneId) -> bool {
    for prefix in ["%output ", "%extended-output ", "%pane-mode-changed "] {
        if let Some(value) = line.strip_prefix(prefix) {
            return value.split_whitespace().next() == Some(selected.as_str());
        }
    }
    // A resize or pane switch can change screen contents without application output.
    [
        "%layout-change ",
        "%window-pane-changed ",
        "%session-window-changed ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

/// Reads tmux's control-mode replies: the attach reply, then the replies to
/// the lines sent, without the replies to hooks.
#[derive(Default)]
struct Parser {
    block: Option<(String, Vec<String>)>,
    attached: bool,
}

impl Parser {
    fn in_block(&self) -> bool {
        self.block.is_some()
    }

    fn push(&mut self, line: &str) -> Option<(bool, Vec<String>)> {
        if let Some((id, lines)) = &mut self.block {
            let end = line
                .strip_prefix("%end ")
                .map(|value| (true, value))
                .or_else(|| line.strip_prefix("%error ").map(|value| (false, value)));
            if let Some((success, value)) = end
                && value == id
            {
                let (id, lines) = self.block.take().unwrap();
                let attach = !std::mem::replace(&mut self.attached, true);
                // Hooks also emit replies, but only commands from control
                // input have flag 1.
                let requested = id.split_whitespace().last() == Some("1");
                return (attach || requested).then_some((success, lines));
            }
            lines.push(line.to_string());
        } else if let Some(id) = line.strip_prefix("%begin ") {
            self.block = Some((id.to_string(), Vec::new()));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(id: &str, generation: u64) -> Target {
        Target {
            host: Host::local(),
            pane_id: PaneId::parse(id).unwrap(),
            session: "one".into(),
            lines: 50,
            generation,
        }
    }

    fn ready(now: Instant) -> (Scheduler, u64) {
        let mut scheduler = Scheduler::new(now, FRAME_INTERVAL);
        scheduler.select(Some(target("%1", 1)), now);
        let Some(Action::Connect { epoch, .. }) = scheduler.next_action(now) else {
            panic!("expected connection");
        };
        assert!(scheduler.complete(epoch, true, vec![], now).is_none());
        (scheduler, epoch)
    }

    #[test]
    fn a_quiet_pane_is_captured_each_second_and_output_is_captured_at_once() {
        let now = Instant::now();
        let mut empty = Scheduler::new(now, FRAME_INTERVAL);
        assert!(empty.next_action(now).is_none());
        assert_eq!(empty.wait(now), None);
        let (mut scheduler, epoch) = ready(now);
        assert!(matches!(
            scheduler.next_action(now),
            Some(Action::Capture(_))
        ));
        assert!(
            scheduler
                .complete(epoch, true, vec!["screen".into()], now)
                .is_some()
        );
        let quiet = now + REFRESH_INTERVAL - Duration::from_millis(1);
        assert!(scheduler.next_action(quiet).is_none());
        assert_eq!(scheduler.wait(quiet), Some(Duration::from_millis(1)));
        assert!(matches!(
            scheduler.next_action(now + REFRESH_INTERVAL),
            Some(Action::Capture(_))
        ));
        let later = now + REFRESH_INTERVAL + FRAME_INTERVAL;
        scheduler.complete(epoch, true, vec!["screen".into()], later);
        scheduler.output(epoch);
        assert!(matches!(
            scheduler.next_action(later + FRAME_INTERVAL),
            Some(Action::Capture(_))
        ));
    }

    #[test]
    fn bursts_coalesce_with_one_capture_in_flight_and_frame_rate_limit() {
        let now = Instant::now();
        let (mut scheduler, epoch) = ready(now);
        assert!(matches!(
            scheduler.next_action(now),
            Some(Action::Capture(_))
        ));
        for _ in 0..1000 {
            scheduler.output(epoch);
            assert!(scheduler.next_action(now).is_none());
        }
        let before = now + FRAME_INTERVAL - Duration::from_nanos(1);
        assert!(scheduler.next_action(before).is_none());
        scheduler.complete(epoch, true, vec![], before);
        assert!(scheduler.next_action(before).is_none());
        assert_eq!(scheduler.wait(before), Some(Duration::from_nanos(1)));
        assert!(matches!(
            scheduler.next_action(now + FRAME_INTERVAL),
            Some(Action::Capture(_))
        ));
        scheduler.complete(epoch, true, vec![], now + FRAME_INTERVAL);
        assert_eq!(scheduler.wait(now + FRAME_INTERVAL), Some(REFRESH_INTERVAL));
    }

    #[test]
    fn slow_capture_never_builds_a_queue_of_obsolete_frames() {
        let now = Instant::now();
        let (mut scheduler, epoch) = ready(now);
        scheduler.next_action(now);
        scheduler.output(epoch);
        let later = now + FRAME_INTERVAL * 3;
        assert!(scheduler.next_action(later).is_none());
        scheduler.complete(epoch, true, vec![], later);
        assert!(matches!(
            scheduler.next_action(later),
            Some(Action::Capture(_))
        ));
        scheduler.complete(epoch, true, vec![], later);
        assert_eq!(scheduler.wait(later), Some(REFRESH_INTERVAL));
    }

    #[test]
    fn selection_change_discards_in_flight_frame_without_bypassing_rate_limit() {
        let now = Instant::now();
        let (mut scheduler, epoch) = ready(now);
        scheduler.next_action(now);
        let selected = target("%2", 2);
        scheduler.select(Some(selected.clone()), now);
        assert!(
            scheduler
                .complete(epoch, true, vec!["old pane".into()], now)
                .is_none()
        );
        assert!(scheduler.next_action(now).is_none());
        let Some(Action::Capture(request)) = scheduler.next_action(now + FRAME_INTERVAL) else {
            panic!("expected capture");
        };
        assert_eq!(request, selected);
        // A new selection generation must also invalidate the same pane's old frame.
        scheduler.select(Some(target("%2", 3)), now + FRAME_INTERVAL);
        assert!(
            scheduler
                .complete(
                    epoch,
                    true,
                    vec!["old generation".into()],
                    now + FRAME_INTERVAL
                )
                .is_none()
        );
    }

    #[test]
    fn a_capture_without_reply_reconnects_at_once_and_ignores_the_old_connection() {
        let now = Instant::now();
        let (mut scheduler, old_epoch) = ready(now);
        scheduler.next_action(now);
        let expired = now + RESPONSE_TIMEOUT;
        assert!(scheduler.next_action(expired).is_none());
        assert!(
            scheduler
                .complete(old_epoch, true, vec!["late".into()], expired)
                .is_none()
        );
        let Some(Action::Connect { epoch, .. }) = scheduler.next_action(expired) else {
            panic!("expected reconnect");
        };
        assert_ne!(old_epoch, epoch);
        scheduler.closed(old_epoch, expired);
        scheduler.output(old_epoch);
        assert!(
            scheduler
                .complete(old_epoch, true, vec![], expired)
                .is_none()
        );
        assert!(matches!(scheduler.phase, Phase::Attaching { .. }));
        scheduler.complete(epoch, true, vec![], expired);
        assert!(matches!(
            scheduler.next_action(expired),
            Some(Action::Capture(_))
        ));
        let (_, frame) = scheduler
            .complete(epoch, true, vec!["recovered".into()], expired)
            .unwrap();
        assert_eq!(frame, "recovered");
        scheduler.output(old_epoch);
        assert!(!scheduler.dirty);
    }

    #[test]
    fn an_attach_without_reply_says_so_and_retries() {
        let now = Instant::now();
        let mut scheduler = Scheduler::new(now, FRAME_INTERVAL);
        scheduler.select(Some(target("%1", 1)), now);
        scheduler.next_action(now);
        let expired = now + RESPONSE_TIMEOUT;
        assert!(matches!(
            scheduler.next_action(expired),
            Some(Action::TimedOut(_))
        ));
        assert_eq!(scheduler.wait(expired), Some(RETRY_INTERVAL));
        assert!(matches!(
            scheduler.next_action(expired + RETRY_INTERVAL),
            Some(Action::Connect { .. })
        ));
    }

    #[test]
    fn attachment_failure_retries_and_deselection_cancels_retry() {
        let now = Instant::now();
        let mut scheduler = Scheduler::new(now, FRAME_INTERVAL);
        scheduler.select(Some(target("%1", 1)), now);
        let Some(Action::Connect { epoch, .. }) = scheduler.next_action(now) else {
            panic!("expected connection")
        };
        let (_, error) = scheduler
            .complete(epoch, false, vec!["no session".into()], now)
            .unwrap();
        assert!(error.contains("no session"));
        assert!(scheduler.next_action(now).is_none());
        assert!(matches!(
            scheduler.next_action(now + RETRY_INTERVAL),
            Some(Action::Connect { .. })
        ));
        scheduler.select(None, now + RETRY_INTERVAL);
        assert!(
            scheduler
                .next_action(now + Duration::from_secs(10))
                .is_none()
        );
        assert_eq!(scheduler.wait(now), None);
    }

    #[test]
    fn another_pane_on_the_same_host_keeps_the_connection() {
        let now = Instant::now();
        let (mut scheduler, epoch) = ready(now);
        scheduler.next_action(now);
        let mut selected = target("%3", 2);
        selected.session = "two".into();
        scheduler.select(Some(selected.clone()), now);
        assert!(
            scheduler
                .complete(epoch, true, vec!["old session".into()], now)
                .is_none()
        );
        let Some(Action::Capture(request)) = scheduler.next_action(now + FRAME_INTERVAL) else {
            panic!("expected capture on the same connection");
        };
        assert_eq!(request, selected);
        // Rows without a pane keep the connection for the next selection.
        scheduler.select(None, now + FRAME_INTERVAL);
        assert_eq!(scheduler.host, Some(HostId::LOCAL));
    }

    #[test]
    fn another_host_connects_anew() {
        let now = Instant::now();
        let (mut scheduler, old_epoch) = ready(now);
        let mut remote = target("%1", 2);
        remote.host = Host {
            id: HostId(1),
            name: "dev".into(),
            ssh: Some("dev@dev".into()),
        };
        scheduler.select(Some(remote.clone()), now);
        let Some(Action::Connect { target, epoch }) = scheduler.next_action(now) else {
            panic!("expected connection")
        };
        assert_eq!(target, remote);
        assert_ne!(epoch, old_epoch);
    }

    #[test]
    fn a_capture_in_another_session_first_moves_the_client_on_its_own_line() {
        let mut selected = target("%3", 1);
        selected.session = "it's two".into();
        let capture = (Reply::Capture, "capture-pane -p -e -N -S -50 -t %3".into());
        assert_eq!(
            capture_commands(Some("it's two"), &selected),
            std::slice::from_ref(&capture)
        );
        let switch = (Reply::Switch, "switch-client -t '=it'\\''s two'".into());
        for shown in [Some("one"), None] {
            assert_eq!(
                capture_commands(shown, &selected),
                [switch.clone(), capture.clone()]
            );
        }
    }

    #[test]
    fn capture_preserves_ansi_blank_rows_and_notification_looking_text() {
        let mut parser = Parser::default();
        parser.push("%begin 123 4 1");
        for line in [
            "\x1b[31mred\x1b[0m",
            "",
            "%output %1 not a notification",
            "%end 999 5 1",
        ] {
            assert!(parser.push(line).is_none());
        }
        let (success, lines) = parser.push("%end 123 4 1").unwrap();
        assert!(success);
        assert_eq!(
            lines,
            [
                "\x1b[31mred\x1b[0m",
                "",
                "%output %1 not a notification",
                "%end 999 5 1"
            ]
        );
        assert!(!parser.in_block());
    }

    #[test]
    fn hook_replies_are_not_replies_to_the_lines_sent() {
        let mut parser = Parser::default();
        parser.push("%begin 123 1 0");
        assert_eq!(parser.push("%end 123 1 0"), Some((true, vec![])));
        parser.push("%begin 123 2 0");
        parser.push("hook output");
        assert!(parser.push("%end 123 2 0").is_none());
        parser.push("%begin 123 3 1");
        parser.push("screen");
        assert_eq!(
            parser.push("%end 123 3 1"),
            Some((true, vec!["screen".into()]))
        );
    }

    #[test]
    fn only_selected_pane_output_invalidates_preview() {
        let selected = PaneId::parse("%1").unwrap();
        assert!(invalidates_preview("%output %1 bytes", &selected));
        assert!(invalidates_preview(
            "%extended-output %1 10 : bytes",
            &selected
        ));
        assert!(!invalidates_preview("%output %10 bytes", &selected));
        assert!(!invalidates_preview("%output %2 bytes", &selected));
        assert!(invalidates_preview("%layout-change @1 layout", &selected));
    }

    #[test]
    fn capture_errors_do_not_desynchronize_next_response() {
        let mut parser = Parser::default();
        parser.push("%begin 123 3 0");
        parser.push("%end 123 3 0");
        parser.push("%begin 123 4 1");
        parser.push("can't find pane");
        assert_eq!(
            parser.push("%error 123 4 1"),
            Some((false, vec!["can't find pane".into()]))
        );
        parser.push("%output %1 ignored");
        parser.push("%begin 123 5 1");
        parser.push("screen");
        assert_eq!(
            parser.push("%end 123 5 1"),
            Some((true, vec!["screen".into()]))
        );
    }
}
