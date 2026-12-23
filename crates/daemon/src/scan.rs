//! Listing the agents in this host's tmux: which panes run one, what each
//! shows, and what its provider reports it doing.

use std::collections::HashSet;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use agent_mux_core::pane::{Pane, PaneId, parse_target};
use agent_mux_core::paths::live_path;
use agent_mux_core::provider::{ProcessTable, Provider, resolve};
use agent_mux_core::tmux::{CLIENT_FORMAT, Client};
use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};

use crate::git;

const PROCESS_TABLE_TTL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
struct ProcessTableCache {
    loaded_at: Instant,
    table: ProcessTable,
}

#[derive(Debug, Clone)]
struct RawPane {
    pane_id: PaneId,
    target: String,
    session: String,
    window: String,
    window_name: String,
    /// The window name follows tmux's active pane instead of being chosen.
    auto_name: bool,
    pane: String,
    path: String,
    cmd: String,
    pid: i32,
    provider_pid: i32,
    width: u16,
    height: u16,
}

/// The agents with their Git state.
pub fn list_panes() -> Result<Vec<Pane>> {
    let _g = smelt_perf::perf::begin("agent.list_panes");
    let mut panes = list_panes_fast()?;
    git::inspect_panes(&mut panes);
    Ok(panes)
}

/// The agents, without their Git state.
pub fn list_panes_fast() -> Result<Vec<Pane>> {
    let _g = smelt_perf::perf::begin("agent.list_panes_fast");
    let mut panes = fetch_panes()?;
    apply_sessions(&mut panes);
    capture_content(&mut panes);
    Ok(panes)
}

/// Gives each pane what its provider reports it doing, and the command that
/// resumes its session. A pane whose provider reports its sessions but does
/// not list it runs one of the provider's tools, such as `smelt diff`, and is
/// dropped. When the report cannot be read, every pane stays and its activity
/// is read from the screen.
fn apply_sessions(panes: &mut Vec<Pane>) {
    let names: HashSet<String> = panes.iter().map(|pane| pane.provider.clone()).collect();
    for name in names {
        let Some(provider) = Provider::find(&name) else {
            continue;
        };
        let reported = provider.sessions.and_then(|sessions| sessions());
        panes.retain_mut(|pane| {
            if pane.provider != name {
                return true;
            }
            let observed = match &reported {
                Some(reported) => {
                    let Some(observed) = u32::try_from(pane.provider_pid)
                        .ok()
                        .and_then(|pid| reported.get(&pid))
                    else {
                        return false;
                    };
                    pane.observed = Some(observed.activity);
                    pane.completed = observed.completed;
                    pane.leftovers = observed.leftovers;
                    Some(observed)
                }
                None => None,
            };
            let session = observed.and_then(|observed| observed.session.as_deref());
            pane.resume = provider.resume_command(session);
            pane.slug = observed
                .and_then(|observed| observed.slug.clone())
                .unwrap_or_default();
            true
        });
    }
}

fn fetch_panes() -> Result<Vec<Pane>> {
    let _g = smelt_perf::perf::begin("tmux.fetch_panes");
    let (tmux_out, clients) = list_tmux_panes()?;
    let pt = load_process_table();
    end_orphaned_previews(&clients, &pt);
    let seen: HashSet<&PaneId> = clients.iter().filter_map(Client::seen_pane).collect();
    let raw = {
        let _g = smelt_perf::perf::begin("provider.resolve_panes");
        resolve_agent_panes(parse_tmux_panes(&tmux_out), &pt)
    };
    smelt_perf::perf::record_value("tmux.agent_panes", raw.len() as u64);
    Ok(raw
        .into_iter()
        .enumerate()
        .map(|(order, r)| Pane {
            target: r.target,
            session: r.session,
            window: r.window,
            window_name: r.window_name,
            pane: r.pane,
            path: r.path,
            focused: seen.contains(&r.pane_id),
            width: r.width,
            height: r.height,
            order,
            provider: r.cmd,
            provider_pid: r.provider_pid,
            ..Pane::new(r.pane_id)
        })
        .collect())
}

/// Ends previews whose sidebar is gone. A preview's client can outlive the
/// connection that started it; init then adopts it, and it keeps receiving
/// output that nobody reads.
fn end_orphaned_previews(clients: &[Client], pt: &ProcessTable) {
    for client in clients
        .iter()
        .filter(|client| client.observer && pt.is_orphan(client.pid))
    {
        let _ = Command::new("kill").arg(client.pid.to_string()).status();
    }
}

fn list_tmux_panes() -> Result<(String, Vec<Client>)> {
    let _g = smelt_perf::perf::begin("tmux.list_panes");
    // The C locale keeps the errors matched below in English; `-u` keeps
    // the tabs between fields, which tmux 3.6 otherwise writes as `_`.
    let out = Command::new("tmux")
        .env("LC_ALL", "C")
        .arg("-u")
        .arg("list-panes")
        .arg("-a")
        .arg("-F")
        .arg("#{session_name}:#{window_index}.#{pane_index}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_pid}\t#{window_name}\t#{pane_id}\t#{pane_width}x#{pane_height}\t#{automatic-rename}")
        .args([";", "list-clients", "-F", CLIENT_FORMAT])
        .output()
        .context("tmux list-panes")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let error = stderr.trim();
        // A cold start has no panes yet. The watcher must be ready so that
        // `attach` and `open` can ask it to create the first session.
        if error.starts_with("no server running on ")
            || (error.starts_with("error connecting to ")
                && error.ends_with(" (No such file or directory)"))
            || matches!(error, "no sessions" | "no current target")
        {
            return Ok((String::new(), Vec::new()));
        }
        return Err(anyhow!(
            "tmux list-panes exited with {}: {error}",
            out.status
        ));
    }
    let output = String::from_utf8_lossy(&out.stdout).into_owned();
    let clients = output.lines().filter_map(Client::parse).collect();
    Ok((output, clients))
}

fn parse_tmux_panes(out: &str) -> Vec<RawPane> {
    let panes: Vec<RawPane> = out
        .trim()
        .lines()
        .filter_map(|line| {
            if line.is_empty() {
                return None;
            }
            let fields: Vec<&str> = line.splitn(8, '\t').collect();
            if fields.len() < 7 {
                return None;
            }
            let (session, window, pane) = parse_target(fields[0]);
            let (width, height) = parse_dims(fields[6]);
            Some(RawPane {
                target: fields[0].to_string(),
                cmd: fields[1].to_string(),
                path: live_path(fields[2]),
                pid: fields[3].parse().unwrap_or(0),
                provider_pid: 0,
                window_name: fields[4].to_string(),
                auto_name: fields.get(7) == Some(&"1"),
                pane_id: PaneId::parse(fields[5])?,
                width,
                height,
                session,
                window,
                pane,
            })
        })
        .collect();
    smelt_perf::perf::record_value("tmux.raw_panes", panes.len() as u64);
    panes
}

fn resolve_agent_panes(raw: Vec<RawPane>, pt: &ProcessTable) -> Vec<RawPane> {
    raw.into_iter()
        .filter_map(|mut r| {
            let matched = resolve(&r.cmd, r.pid, pt)?;
            r.cmd = matched.name;
            r.provider_pid = matched.pid;
            r.window_name = agent_window_name(r.auto_name, &r.window_name, &r.cmd);
            Some(r)
        })
        .collect()
}

/// The label for an agent's window. tmux names an unnamed window after its
/// active pane, which is not the agent once the window is split, so unnamed
/// windows take the agent's name. A name the user chose is kept.
fn agent_window_name(auto_named: bool, tmux_name: &str, agent: &str) -> String {
    if auto_named {
        agent.to_string()
    } else {
        tmux_name.to_string()
    }
}

fn load_process_table() -> ProcessTable {
    static CACHE: OnceLock<Mutex<Option<ProcessTableCache>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));

    if let Ok(cache) = cache.lock()
        && let Some(entry) = cache.as_ref()
        && entry.loaded_at.elapsed() < PROCESS_TABLE_TTL
    {
        smelt_perf::perf::record_value("process.snapshot_cache_hit", 1);
        return entry.table.clone();
    }

    let _g = smelt_perf::perf::begin("process.snapshot");
    let table = ProcessTable::capture();

    if let Ok(mut cache) = cache.lock() {
        *cache = Some(ProcessTableCache {
            loaded_at: Instant::now(),
            table: table.clone(),
        });
    }
    table
}

/// Hashes the recent content of every pane with one tmux call. A pane
/// that closes mid-call stops tmux's command chain, so then each pane is
/// captured on its own.
fn capture_content(panes: &mut [Pane]) {
    let _g = smelt_perf::perf::begin("tmux.capture_content_all");
    match capture_contents(panes.iter().map(|pane| &pane.pane_id)) {
        Some(contents) => {
            for (pane, content) in panes.iter_mut().zip(contents) {
                smelt_perf::perf::record_value("tmux.capture_bytes", content.len() as u64);
                pane.content_hash = short_hash(&content);
            }
        }
        None => {
            for pane in panes {
                pane.content_hash = capture_pane_content(&pane.pane_id);
            }
        }
    }
}

/// The last lines of each pane, in order, or None when a capture failed.
fn capture_contents<'a>(pane_ids: impl Iterator<Item = &'a PaneId>) -> Option<Vec<Vec<u8>>> {
    let marker = format!(
        "agent-mux-capture-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
    );
    let mut command = Command::new("tmux");
    let mut count = 0;
    for pane_id in pane_ids {
        if count > 0 {
            command.arg(";");
        }
        command.args([
            "capture-pane",
            "-p",
            "-e",
            "-S",
            "-10",
            "-t",
            pane_id.as_str(),
        ]);
        command.args([";", "display-message", "-p", &marker]);
        count += 1;
    }
    if count == 0 {
        return Some(Vec::new());
    }
    let out = command.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let contents = split_captures(&out.stdout, marker.as_bytes());
    (contents.len() == count).then_some(contents)
}

/// Splits chained capture output at each `marker` line. Each part keeps
/// its bytes without trailing newlines, as a lone capture would.
fn split_captures(output: &[u8], marker: &[u8]) -> Vec<Vec<u8>> {
    let mut contents = Vec::new();
    let mut current = Vec::new();
    for line in output.split(|byte| *byte == b'\n') {
        if line == marker {
            contents.push(trim_trailing_newlines(std::mem::take(&mut current)));
        } else {
            current.extend_from_slice(line);
            current.push(b'\n');
        }
    }
    contents
}

fn capture_pane_content(pane_id: &PaneId) -> String {
    let _g = smelt_perf::perf::begin("tmux.capture_pane_content");
    let Ok(out) = Command::new("tmux")
        .arg("capture-pane")
        .arg("-t")
        .arg(pane_id.as_str())
        .arg("-p")
        .arg("-e")
        .arg("-S")
        .arg("-10")
        .output()
    else {
        return String::new();
    };
    let content = trim_trailing_newlines(out.stdout);
    smelt_perf::perf::record_value("tmux.capture_bytes", content.len() as u64);
    short_hash(&content)
}

fn trim_trailing_newlines(mut data: Vec<u8>) -> Vec<u8> {
    while data.last().is_some_and(|b| *b == b'\n') {
        data.pop();
    }
    data
}

fn short_hash(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// The last `lines` lines of a pane, with their colors.
pub fn capture_pane(pane_id: &PaneId, lines: usize) -> Result<String> {
    let _g = smelt_perf::perf::begin("tmux.capture_preview");
    let out = Command::new("tmux")
        .arg("capture-pane")
        .arg("-t")
        .arg(pane_id.as_str())
        .arg("-e")
        // Keep trailing cells: a TUI that fills its background by erasing would otherwise lose it
        // after the last printed character of every row.
        .arg("-N")
        .arg("-p")
        .arg("-S")
        .arg(format!("-{lines}"))
        .output()
        .with_context(|| format!("capture-pane {pane_id}"))?;
    if !out.status.success() {
        return Err(anyhow!("capture-pane {pane_id} exited with {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_dims(s: &str) -> (u16, u16) {
    let mut parts = s.trim().splitn(2, 'x');
    let width = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let height = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    (width, height)
}

#[cfg(test)]
mod tests {
    use super::{agent_window_name, short_hash};

    #[test]
    fn chained_captures_split_into_the_bytes_of_lone_captures() {
        let output = b"one\ntwo\n\n\nM\n\nM\nthree\nM\n";
        assert_eq!(
            super::split_captures(output, b"M"),
            [b"one\ntwo".to_vec(), Vec::new(), b"three".to_vec()]
        );
    }

    #[test]
    fn unnamed_windows_are_labelled_by_their_agent_not_the_active_pane() {
        assert_eq!(agent_window_name(true, "zsh", "smelt"), "smelt");
        assert_eq!(agent_window_name(false, "backend", "smelt"), "backend");
    }

    #[test]
    fn ansi_only_change_produces_activity_hash_change() {
        let red = b"\x1b[31mWorking\x1b[0m";
        let blue = b"\x1b[34mWorking\x1b[0m";

        assert_ne!(short_hash(red), short_hash(blue));
    }

    #[test]
    fn stable_ansi_content_produces_stable_hash() {
        let content = b"\x1b[32mCompleted\x1b[0m";

        assert_eq!(short_hash(content), short_hash(content));
    }
}
