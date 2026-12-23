use std::sync::mpsc;

use agent_mux_config::{ActionMode, Builtin, Checkout, Config};
use agent_mux_core::pane::PaneStatus;
use agent_mux_core::state::CachedWorktree;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use super::config_error::{config_error_lines, render_config_error};
use super::model::{Kind, first_pane, next_pane};
use super::preview::{render_empty_preview, render_preview};
use super::runtime::LatestPreview;
use super::sidebar::{
    HostPrefix, WORKTREE_COLOR, display_width, pane_label, provider_style, render, render_pane_row,
    render_sidebar, truncate_width,
};
use super::*;
use crate::cache::Selection;
use crate::keymap::{Command, Lookup};
use crate::summary;

const PARKED: Section = Section::new(Kind::Parked);
const STASHED: Section = Section::new(Kind::Stashed);
const IDLE: Section = Section::new(Kind::Idle);

fn key(id: &str) -> PaneKey {
    PaneKey {
        host: HostId::LOCAL,
        id: PaneId::parse(id).unwrap(),
    }
}

fn checkout(root: &str, path: &str) -> CheckoutKey {
    CheckoutKey::new(HostId::LOCAL, root, path)
}

#[test]
fn preview_shows_the_screen_with_its_last_row_at_the_bottom() {
    let mut app = app_with_panes(vec![pane("%1", 0)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    let rows = |app: &mut App, capture: &str| {
        app.previews.insert(key("%1"), Capture::new(capture.into()));
        let mut grid = smelt_term::grid::Grid::new(10, 4);
        render_preview(&mut grid.slice_mut(Rect::new(0, 0, 10, 4)), app);
        (0..4)
            .map(|row| {
                let text: String = (0..10)
                    .map(|col| grid.cell(col, row).symbol.as_str().to_string())
                    .collect();
                text.trim_end().to_string()
            })
            .collect::<Vec<_>>()
    };
    // A short screen keeps its blank rows, and ends on the last row.
    assert_eq!(rows(&mut app, "top\n   \nend\n"), ["", "top", "", "end"]);
    // A long one shows its end.
    assert_eq!(rows(&mut app, "1\n2\n3\n4\n5\n   \n"), ["3", "4", "5", ""]);
}

#[test]
fn a_status_line_takes_the_last_row_under_the_list_and_the_preview() {
    let mut app = app_with_panes(vec![pane("%1", 0)]);
    app.resize(80, 10);
    let preview = |app: &App| app.resolved_layout().leaf_rect(PREVIEW).unwrap();
    assert_eq!(preview(&app).height, 10);
    assert!(app.set_status_line("\x1b[42m[dev] 1:smelt*"));
    assert!(!app.set_status_line("\x1b[42m[dev] 1:smelt*"));
    assert_eq!(preview(&app).height, 9);
    let status_line = app.resolved_layout().leaf_rect(STATUS_LINE).unwrap();
    assert_eq!((status_line.y, status_line.height), (9, 1));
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
    app_on_hosts(vec![Host::local()], panes)
}

fn app_on_hosts(hosts: Vec<Host>, panes: Vec<Pane>) -> App {
    let hosts = hosts
        .into_iter()
        .map(|host| {
            let color = (!host.is_local()).then_some(Color::Magenta);
            HostState::new(host, color)
        })
        .collect();
    let keymap = Keymap::new(&Config::default()).unwrap();
    let mut app = App::new(hosts, keymap, ViewState::default());
    app.panes = panes.into_iter().map(|pane| (pane.key(), pane)).collect();
    app.focus_startup_session();
    app
}

fn snapshot_with_pane(revision: u64, generation: u64, pane: Pane) -> Snapshot {
    let mut cached = agent_mux_core::state::cache_panes(std::slice::from_ref(&pane));
    cached[0].last_status = Some(pane.status);
    Snapshot {
        revision,
        generation,
        panes: cached,
        ..Snapshot::default()
    }
}

#[test]
fn saved_marks_merge_into_the_hosts_state_without_losing_reads_from_elsewhere() {
    use agent_mux_core::state::UiPaneState;

    let epoch = chrono::Utc::now();
    let mut first = pane("%1", 0);
    first.stashed = true;
    first.status = PaneStatus::Unread;
    first.park_epoch = Some(epoch);
    let mut app = app_with_panes(vec![first, pane("%2", 1)]);
    app.cursor = app.find_pane(&key("%2")).unwrap();
    app.pending_unread_changes.insert(key("%1"), false);
    let mut state = UiState::default();
    state.panes.insert(
        "%1".into(),
        UiPaneState {
            forced_unread: true,
            ..UiPaneState::default()
        },
    );
    state.panes.insert(
        "%2".into(),
        UiPaneState {
            read_epoch: Some(epoch),
            ..UiPaneState::default()
        },
    );
    state.panes.insert("%99".into(), UiPaneState::default());

    app.ui_update(HostId::LOCAL).apply(&mut state);
    assert_eq!(state.panes.len(), 2);
    assert!(state.panes["%1"].stashed);
    assert!(!state.panes["%1"].forced_unread);
    assert_eq!(state.panes["%1"].read_epoch, Some(epoch));
    assert_eq!(state.panes["%2"].read_epoch, Some(epoch));
    assert_eq!(
        app.current_view_state().pane,
        Some(Selection {
            host: String::new(),
            key: "%2".into()
        })
    );
}

fn far() -> Host {
    Host {
        id: HostId(1),
        name: "far".into(),
        ssh: Some("far@far".into()),
        transport: Default::default(),
    }
}

/// `%1` here and `%1` on far, the same tmux ID on two machines.
fn two_host_app() -> App {
    let mut remote = pane("%1", 0);
    remote.host = HostId(1);
    remote.target = "far:1.0".into();
    app_on_hosts(vec![Host::local(), far()], vec![pane("%1", 0), remote])
}

fn remote_key(id: &str) -> PaneKey {
    PaneKey {
        host: HostId(1),
        id: PaneId::parse(id).unwrap(),
    }
}

#[test]
fn hosts_share_sections_and_keep_equal_pane_ids_apart() {
    let mut app = two_host_app();
    assert_eq!(app.panes.len(), 2);
    let panes: Vec<_> = app
        .items
        .iter()
        .filter(|item| matches!(item, TreeItem::Pane(_)))
        .cloned()
        .collect();
    // This machine's projects come first.
    assert_eq!(
        panes,
        [TreeItem::Pane(key("%1")), TreeItem::Pane(remote_key("%1"))]
    );
    // Stashing on one machine leaves the other machine's pane alone.
    app.cursor = app.find_pane(&remote_key("%1")).unwrap();
    app.toggle_stash();
    assert!(app.panes[&remote_key("%1")].stashed);
    assert!(!app.panes[&key("%1")].stashed);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    app.toggle_stash();
    // One stash holds the agents of all hosts.
    let headers: Vec<_> = app
        .items
        .iter()
        .filter(|item| matches!(item, TreeItem::SectionHeader(..)))
        .collect();
    assert_eq!(
        headers,
        [&TreeItem::SectionHeader(Section::new(Kind::Stashed), 2)]
    );
}

#[test]
fn other_hosts_prefix_their_names_in_their_color_grey_while_unreachable() {
    let mut app = two_host_app();
    assert_eq!(HostPrefix::of(&app, HostId::LOCAL), None);
    assert_eq!(
        HostPrefix::of(&app, HostId(1)),
        Some(HostPrefix {
            host: "far".into(),
            color: Color::Magenta,
        })
    );
    app.host_mut(HostId(1)).err = Some("timeout".into());
    assert_eq!(
        HostPrefix::of(&app, HostId(1)).map(|prefix| prefix.color),
        Some(Color::DarkGrey)
    );
}

#[test]
fn a_cached_host_shows_its_panes_until_its_daemon_answers() {
    let mut app = app_on_hosts(vec![Host::local(), far()], Vec::new());
    app.apply_host_cache(
        HostId(1),
        HostCache {
            snapshot: snapshot_with_pane(40, 9, pane("%1", 0)),
            ui_state: UiState::default(),
        },
    );
    assert!(app.panes.contains_key(&remote_key("%1")));
    // A restarted daemon starts its revisions over, and still replaces the cache.
    assert!(app.apply_snapshot(
        HostId(1),
        snapshot_with_pane(1, 1, pane("%2", 0)),
        UiState::default()
    ));
    assert!(app.panes.contains_key(&remote_key("%2")));
    assert!(!app.panes.contains_key(&remote_key("%1")));
}

#[test]
fn remote_marks_go_to_their_host_and_hold_until_it_confirms() {
    let mut app = two_host_app();
    app.cursor = app.find_pane(&remote_key("%1")).unwrap();
    app.toggle_stash();
    app.save_state();

    let [(host, update)] = app.outbox.as_slice() else {
        panic!("one update for far: {:?}", app.outbox);
    };
    assert_eq!(*host, HostId(1));
    assert!(update.panes["%1"].stashed);
    assert!(app.hosts[0].ui_state.panes.is_empty());
    assert!(app.hosts[1].ui_state.panes["%1"].stashed);

    // far's own copy, from before the update, does not undo the stash.
    let mut snapshot = snapshot_with_pane(1, 1, pane("%1", 0));
    snapshot.panes[0].target = "far:1.0".into();
    app.apply_snapshot(HostId(1), snapshot.clone(), UiState::default());
    assert!(app.panes[&remote_key("%1")].stashed);

    // Once far confirms, its state is the truth again.
    let confirmed = app.hosts[1].ui_state.clone();
    app.finish_save(HostId(1), Ok(confirmed));
    assert_eq!(app.hosts[1].saving, 0);
    snapshot.generation = 2;
    snapshot.revision = 2;
    app.apply_snapshot(HostId(1), snapshot, UiState::default());
    assert!(!app.panes[&remote_key("%1")].stashed);
}

#[test]
fn actions_run_on_the_host_of_the_selected_agent() {
    let mut app = two_host_app();
    app.cursor = app.find_pane(&remote_key("%1")).unwrap();
    let target = app.action_target(Checkout::Selected).unwrap();
    assert_eq!(target.host, far());
    app.cursor = app.find_pane(&key("%1")).unwrap();
    assert!(
        app.action_target(Checkout::Selected)
            .unwrap()
            .host
            .is_local()
    );
}

#[test]
fn the_saved_selection_names_its_host() {
    let mut app = two_host_app();
    app.host_mut(HostId::LOCAL).host.name = "far".into();
    app.cursor = app.find_pane(&remote_key("%1")).unwrap();
    app.save_state();
    assert_eq!(
        app.view_state.pane,
        Some(Selection {
            host: "far".into(),
            key: "%1".into()
        })
    );
    app.cursor = 0;
    app.focus_startup_session();
    assert_eq!(app.current_pane().unwrap().key(), remote_key("%1"));
}

fn dormant(name: &str) -> agent_mux_core::workspace::Workspace {
    use agent_mux_core::workspace::{PaneRecipe, Window};
    agent_mux_core::workspace::Workspace {
        name: name.into(),
        path: "/repo".into(),
        dormant: true,
        used: 0,
        windows: vec![Window {
            index: 1,
            name: None,
            layout: "a1b2,200x50,0,0,1".into(),
            active: true,
            panes: vec![PaneRecipe {
                path: "/repo".into(),
                program: "smelt".into(),
                resume: Some("smelt --resume ab".into()),
                active: true,
                stashed: false,
            }],
        }],
    }
}

/// One live agent, and the dormant workspaces `names` on this machine.
fn app_with_dormant(names: &[&str]) -> App {
    let mut app = app_with_panes(vec![pane("%1", 0)]);
    let mut snapshot = snapshot_with_pane(1, 1, pane("%1", 0));
    snapshot.dormant = names.iter().map(|name| dormant(name)).collect();
    app.apply_snapshot(HostId::LOCAL, snapshot, UiState::default());
    app
}

fn dormant_key(name: &str) -> WorkspaceKey {
    WorkspaceKey {
        host: HostId::LOCAL,
        name: name.into(),
    }
}

const DORMANT: Section = Section::new(Kind::Dormant);

#[test]
fn dormant_workspaces_wait_last_in_a_closed_section_of_both_views() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_dormant(&["work", "notes"]);
    assert_eq!(
        app.items[app.items.len() - 2..],
        [TreeItem::SectionSpacer, TreeItem::SectionHeader(DORMANT, 2)]
    );
    app.select_cursor(app.items.len() - 1, false);
    app.handle_key(KeyEvent::from(KeyCode::Enter), &tx);
    assert_eq!(
        app.items[app.items.len() - 2..],
        [
            TreeItem::Dormant(dormant_key("notes")),
            TreeItem::Dormant(dormant_key("work")),
        ]
    );
    app.switch_view(View::Projects);
    assert!(app.items.contains(&TreeItem::SectionHeader(DORMANT, 2)));
}

#[test]
fn dormant_rows_restore_once_and_change_on_their_host() {
    let (tx, _rx) = mpsc::channel();
    let press = |ch| KeyEvent::from(KeyCode::Char(ch));
    let mut app = app_with_dormant(&["work", "notes"]);
    app.select_item(TreeItem::Dormant(dormant_key("work")));

    app.handle_key(KeyEvent::from(KeyCode::Enter), &tx);
    app.handle_key(KeyEvent::from(KeyCode::Enter), &tx);
    assert_eq!(app.restoring, Some(dormant_key("work")));
    assert_eq!(
        app.workspace_changes,
        [(dormant_key("work"), WorkspaceChange::Restore)]
    );

    app.workspace_changes.clear();
    app.select_item(TreeItem::Dormant(dormant_key("notes")));
    app.handle_key(press('d'), &tx);
    app.handle_key(press('d'), &tx);
    assert_eq!(
        app.workspace_changes,
        [(dormant_key("notes"), WorkspaceChange::Forget)]
    );
    assert!(app.dormant_workspace(&dormant_key("notes")).is_none());
    assert_eq!(
        app.items[app.cursor],
        TreeItem::Dormant(dormant_key("work"))
    );
}

#[test]
fn forgetting_dormant_workspaces_keeps_the_cursor_out_of_stashed_rows() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(Vec::new());
    let ui_state = UiState {
        panes: HashMap::from([(
            "%1".into(),
            agent_mux_core::state::UiPaneState {
                stashed: true,
                ..Default::default()
            },
        )]),
        ..UiState::default()
    };
    let refresh = |app: &mut App, generation, names: &[&str]| {
        let mut snapshot = snapshot_with_pane(generation, generation, pane("%1", 0));
        snapshot.dormant = names.iter().map(|name| dormant(name)).collect();
        assert!(app.apply_snapshot(HostId::LOCAL, snapshot, ui_state.clone()));
    };
    let forget = |app: &mut App| {
        for _ in 0..2 {
            app.handle_key(KeyEvent::from(KeyCode::Char('d')), &tx);
        }
    };

    refresh(&mut app, 1, &["notes", "work"]);
    app.select_item(TreeItem::Dormant(dormant_key("notes")));
    let cursor = app.cursor;
    forget(&mut app);
    assert_eq!(app.cursor, cursor);
    refresh(&mut app, 2, &["work"]);
    assert_eq!(app.cursor, cursor);
    assert_eq!(app.current_dormant(), Some(dormant_key("work")));

    forget(&mut app);
    refresh(&mut app, 3, &[]);
    assert_eq!(app.items, [TreeItem::SectionHeader(STASHED, 1)]);
    assert_eq!(app.cursor, 0);
}

#[test]
fn saving_removes_empty_entries_after_unstash() {
    let mut app = app_with_panes(vec![pane("%1", 0)]);
    let marks = |app: &App| app.hosts[0].ui_state.panes.get("%1").cloned();
    app.panes.get_mut(&key("%1")).unwrap().stashed = true;
    app.save_state();
    assert!(marks(&app).unwrap().stashed);
    app.panes.get_mut(&key("%1")).unwrap().stashed = false;
    app.save_state();
    assert_eq!(marks(&app), None);
    app.pending_unread_changes.insert(key("%1"), true);
    app.save_state();
    assert!(marks(&app).unwrap().forced_unread);
    assert!(marks(&app).unwrap().read_epoch.is_none());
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
        Effect::None
    ));
    assert!(app.err.is_none());
}

#[test]
fn slow_ui_receives_the_latest_frame_of_each_pane_with_one_wakeup() {
    let latest = LatestPreview::default();
    let key = |id: &str| PaneKey {
        host: HostId::LOCAL,
        id: PaneId::parse(id).unwrap(),
    };
    let mut wakeups = 0;
    for generation in 0..1000 {
        wakeups += usize::from(latest.replace(key("%1"), Ok(format!("frame {generation}"))));
    }
    wakeups += usize::from(latest.replace(key("%2"), Ok("other pane".into())));
    assert_eq!(wakeups, 1);
    let frames = latest.take();
    assert_eq!(frames[&key("%1")].as_deref(), Ok("frame 999"));
    assert_eq!(frames[&key("%2")].as_deref(), Ok("other pane"));
    assert!(latest.take().is_empty());
    assert!(latest.replace(key("%1"), Ok("next frame".into())));
}

#[test]
fn a_frame_error_keeps_the_last_screen_and_shows_only_without_one() {
    let mut app = app_with_panes(vec![pane("%1", 0)]);
    let key = PaneKey {
        host: HostId::LOCAL,
        id: PaneId::parse("%1").unwrap(),
    };
    assert_eq!(
        app.apply_frame(key.clone(), Err("reconnecting".into())),
        Some(true)
    );
    assert_eq!(app.previews[&key].text, "preview reconnecting");
    assert_eq!(
        app.apply_frame(key.clone(), Ok("screen".into())),
        Some(false)
    );
    assert_eq!(
        app.apply_frame(key.clone(), Err("reconnecting".into())),
        None
    );
    assert_eq!(app.apply_frame(key.clone(), Ok("screen".into())), None);
    assert_eq!(app.previews[&key].text, "screen");
}

#[test]
fn late_cached_snapshot_cannot_undo_fresh_status() {
    let mut app = app_with_panes(Vec::new());
    let mut busy = pane("%1", 0);
    busy.status = PaneStatus::Busy;
    assert!(app.apply_snapshot(
        HostId::LOCAL,
        snapshot_with_pane(5, 3, busy),
        UiState::default()
    ));
    assert!(!app.apply_snapshot(
        HostId::LOCAL,
        snapshot_with_pane(4, 2, pane("%1", 0)),
        UiState::default()
    ));
    assert_eq!(app.current_pane().unwrap().status, PaneStatus::Busy);
    assert_eq!(app.hosts[0].snapshot_revision, 5);
}

#[test]
fn revision_advances_even_when_display_generation_does_not() {
    let mut app = app_with_panes(Vec::new());
    assert!(app.apply_snapshot(
        HostId::LOCAL,
        snapshot_with_pane(10, 5, pane("%1", 0)),
        UiState::default()
    ));
    assert!(!app.apply_snapshot(
        HostId::LOCAL,
        snapshot_with_pane(12, 5, pane("%1", 0)),
        UiState::default()
    ));
    assert_eq!(app.hosts[0].snapshot_revision, 12);
    assert!(!app.apply_snapshot(
        HostId::LOCAL,
        snapshot_with_pane(11, 6, pane("%2", 0)),
        UiState::default()
    ));
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    assert_eq!(app.hosts[0].snapshot_generation, 5);
}

#[test]
fn old_ui_state_cannot_reapply_a_removed_stash_entry() {
    let mut app = app_with_panes(Vec::new());
    let now = chrono::Utc::now();
    let current = UiState {
        updated_at: Some(now),
        ..UiState::default()
    };
    assert!(app.apply_snapshot(
        HostId::LOCAL,
        snapshot_with_pane(1, 1, pane("%1", 0)),
        current
    ));
    let stale = UiState {
        updated_at: Some(now - chrono::Duration::seconds(1)),
        panes: HashMap::from([(
            "%1".into(),
            agent_mux_core::state::UiPaneState {
                stashed: true,
                ..Default::default()
            },
        )]),
        ..UiState::default()
    };
    assert!(app.apply_snapshot(
        HostId::LOCAL,
        snapshot_with_pane(2, 2, pane("%1", 0)),
        stale
    ));
    assert!(!app.panes[&key("%1")].stashed);
    assert!(app.hosts[0].ui_state.panes.is_empty());
}

#[test]
fn tab_background_includes_padding_and_projects_align_with_tab_text() {
    let mut agent = pane("%1", 0);
    agent.project_root = "/repo".into();
    agent.checkout = "/repo".into();
    let mut app = checkout_app(vec![agent]);
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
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
    // The status column aligns with the tab text, the name follows it.
    assert_eq!(grid.cell(1, 1).symbol.as_str(), "○");
    assert_eq!(grid.cell(3, 1).symbol.as_str(), "r");
    assert_eq!(grid.cell(3, 1).style.fg, Some(Color::White));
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
    app.daemon_err = Some("validate installed executable: replacement validation timed out".into());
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
    assert_eq!(app.view_state.sidebar_width, 36);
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
        Effect::Redraw
    ));
    assert_eq!(surface.active_split(), Some(app.sidebar.id()));
    app.handle_mouse(
        &mut surface,
        mouse(MouseEventKind::Drag(MouseButton::Left), 50),
    );
    assert_eq!(
        app.view_state.sidebar_width, 36,
        "save only at gesture completion"
    );
    app.handle_mouse(
        &mut surface,
        mouse(MouseEventKind::Up(MouseButton::Left), 54),
    );
    assert_eq!(
        app.view_state.sidebar_width, 54,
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
        Effect::None
    ));
    surface.set_terminal_size(39, 24);
    app.resize(39, 24);
    render(&mut surface, &mut app, &mut Vec::new()).unwrap();
    app.save_state();
    assert_eq!(app.view_state.sidebar_width, 97);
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
        .insert(key("%1"), Capture::new("first agent".into()));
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
    // A capture that arrives soon replaces a blank preview, not a placeholder.
    assert!(!text(&mut app).contains("loading preview"));
    if let Some((_, since)) = &mut app.preview_missing {
        *since -= LOADING_DELAY;
    }
    assert!(text(&mut app).contains("loading preview"));
    app.handle_key(KeyEvent::from(KeyCode::Char('k')), &tx);
    app.switch_view(View::Projects);
    app.switch_view(View::Agents);
    assert!(text(&mut app).contains("first agent"));
}

#[test]
fn preview_ansi_graphemes_survive_resize_and_clip_at_pane_boundary() {
    let mut app = app_with_panes(vec![pane("%1", 0)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    app.previews.insert(
        key("%1"),
        Capture::new("\x1b[31me\x1b[32m\u{301}界 tail".into()),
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
fn without_a_range_commands_act_on_the_cursors_agent() {
    let mut app = app_with_panes(vec![pane("%41", 0), pane("%42", 1)]);
    app.cursor = app.find_pane(&key("%42")).unwrap();

    assert_eq!(app.target_panes(), [key("%42")]);
}

#[test]
fn attention_motion_stays_in_selected_section_and_falls_back_to_work() {
    for section in [None, Some(PARKED), Some(STASHED)] {
        for has_unread in [false, true] {
            let mut panes = Vec::new();
            for (group, group_section) in
                [None, Some(PARKED), Some(STASHED)].into_iter().enumerate()
            {
                for member in 0..4 {
                    let mut agent =
                        parked(&format!("%{}", group * 4 + member + 1), group * 4 + member);
                    agent.stashed = group_section == Some(STASHED);
                    if group_section != Some(PARKED) {
                        agent.parked_since = None;
                    }
                    // Other sections always have unread news to test isolation.
                    agent.status = match member {
                        0 if has_unread || group_section != section => PaneStatus::WaitingUnread,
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
                Some(PARKED) => 5,
                Some(STASHED) => 9,
                _ => unreachable!(),
            };
            app.select_item(TreeItem::Pane(key(&format!("%{base}"))));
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
        app.view_state.pane = Some(Selection {
            host: String::new(),
            key: "%1".into(),
        });
        app.focus_startup_session();
        for _ in 0..2 {
            assert_eq!(app.expanded_section, None);
            assert_eq!(
                app.current_pane().map(|pane| pane.pane_id.as_str()),
                if only_stashed { None } else { Some("%2") }
            );
            app.replace_panes(HostId::LOCAL, app.panes.values().cloned().collect());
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
    app.view_state.worktree = Some(Selection {
        host: String::new(),
        key: "/repo".into(),
    });
    app.focus_startup_session();
    assert_eq!(app.current_worktree().unwrap().1.path, "/idle");
    assert_eq!(app.expanded_section, Some(IDLE));
}

#[test]
fn stashing_selects_next_main_session() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1), pane("%3", 2)]);
    app.cursor = app.find_pane(&key("%2")).unwrap();

    assert_eq!(app.toggle_stash(), Some(true));
    assert_eq!(
        app.current_pane().map(|pane| pane.pane_id.as_str()),
        Some("%3")
    );
    assert!(app.panes[&key("%2")].stashed);
}

#[test]
fn undo_takes_back_a_stash_and_redo_does_it_again() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1), pane("%3", 2)]);
    app.cursor = app.find_pane(&key("%2")).unwrap();
    press(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
    assert!(app.panes[&key("%2")].stashed);

    press(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
    assert!(!app.panes[&key("%2")].stashed);
    assert_eq!(app.items.get(app.cursor), Some(&TreeItem::Pane(key("%2"))));

    press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert!(app.panes[&key("%2")].stashed);
    press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(!app.panes[&key("%2")].stashed);
    assert!(matches!(
        press(&mut app, KeyCode::Char('u'), KeyModifiers::NONE),
        Effect::None
    ));
}

#[test]
fn undo_takes_back_a_range_and_its_read_changes_in_one_step() {
    let mut unread = pane("%2", 1);
    unread.status = PaneStatus::Unread;
    let mut app = app_with_panes(vec![pane("%1", 0), unread, pane("%3", 2)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    press(&mut app, KeyCode::Char('R'), KeyModifiers::NONE);
    assert_eq!(app.panes[&key("%2")].status, PaneStatus::Idle);
    press(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
    assert!(app.panes[&key("%1")].stashed && app.panes[&key("%2")].stashed);

    press(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
    assert!(!app.panes[&key("%1")].stashed && !app.panes[&key("%2")].stashed);
    assert_eq!(app.panes[&key("%2")].status, PaneStatus::Idle);
    press(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
    assert_eq!(app.panes[&key("%2")].status, PaneStatus::Unread);
    let (_, update) = app.outbox.last().expect("marks sent");
    assert_eq!(update.panes["%2"].read, Some(ReadMark::Unread));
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
        ("%3", Some(PARKED)),
        ("%4", Some(PARKED)),
        ("%1", Some(STASHED)),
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
    app.remove_panes(&app.target_panes());
    app.restore_pending_kill(&key("%2"));
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    assert_eq!(app.expanded_section, Some(PARKED));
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
        .position(|item| matches!(item, TreeItem::SectionHeader(STASHED, _)))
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
            TreeItem::Pane(key) => Some(key.id.to_string()),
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
    app.panes.get_mut(&key("%2")).unwrap().status_changed_at =
        chrono::DateTime::from_timestamp(1000, 0);
    app.rebuild_items();
    assert_eq!(pane_ids(&app), ["%1", "%2", "%3"]);
}

#[test]
fn agent_groups_sort_by_name_and_agents_by_tmux_order() {
    let agent = |id: &str, order, root: &str| Pane {
        project_root: root.into(),
        project_short: root.trim_start_matches('/').into(),
        checkout: root.into(),
        ..pane(id, order)
    };
    // `/smelt` has an agent first in tmux, as in a session named `audit`.
    let app = app_with_panes(vec![
        agent("%1", 0, "/smelt"),
        agent("%2", 1, "/cursortab"),
        agent("%3", 2, "/smelt"),
    ]);
    let groups: Vec<&str> = app
        .items
        .iter()
        .filter_map(|item| match item {
            TreeItem::ProjectGroup(_, main) => Some(main.root.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(groups, ["/cursortab", "/smelt"]);
    assert_eq!(pane_ids(&app), ["%2", "%1", "%3"]);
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
            .any(|item| matches!(item, TreeItem::ProjectHeader(_) | TreeItem::Worktree(_)))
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
    app.select_item(TreeItem::Worktree(checkout(
        "/repo",
        "/repo/.worktrees/feature",
    )));
    app.handle_key(KeyEvent::from(KeyCode::Tab), &tx);
    app.cursor = app.find_pane(&key("%2")).unwrap();
    app.handle_key(KeyEvent::from(KeyCode::Tab), &tx);
    assert_eq!(app.current_worktree().unwrap().1.branch, "feature");
    assert!(pane_ids(&app).is_empty());
    app.replace_panes(HostId::LOCAL, app.panes.values().cloned().collect());
    app.handle_key(KeyEvent::from(KeyCode::BackTab), &tx);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    app.save_state();
    let saved = |selection: &Option<Selection>| selection.as_ref().map(|s| s.key.clone());
    assert_eq!(saved(&app.view_state.pane).as_deref(), Some("%2"));
    assert_eq!(
        saved(&app.view_state.worktree).as_deref(),
        Some("/repo/.worktrees/feature")
    );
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
    app.select_item(TreeItem::Worktree(checkout(
        "/repo",
        "/repo/.worktrees/feature",
    )));
    app.switch_view(View::Agents);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    assert_eq!(app.expanded_section, Some(PARKED));
    app.switch_view(View::Projects);
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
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
    app.hidden_selection = Some(TreeItem::Pane(key("%2")));
    app.select_item(TreeItem::Worktree(checkout(
        "/repo",
        "/repo/.worktrees/feature",
    )));
    app.switch_view(View::Agents);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    assert_eq!(app.expanded_section, Some(STASHED));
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
    app.hidden_selection = Some(TreeItem::Pane(key("%1")));
    app.select_item(TreeItem::Worktree(checkout(
        "/repo",
        "/repo/.worktrees/feature",
    )));
    app.switch_view(View::Agents);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    app.switch_view(View::Projects);
    app.projects.push(project("/empty"));
    app.hosts[0].ui_state.projects.push("/empty".into());
    app.rebuild_items();
    app.select_item(TreeItem::Worktree(checkout("/empty", "/empty")));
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
        app.select_item(TreeItem::Pane(key("%1")));
        app.switch_view(View::Projects);
        if navigate {
            app.select_item(TreeItem::Worktree(checkout(
                "/repo",
                "/repo/.worktrees/feature",
            )));
        }
        app.projects[0].worktrees.push(CachedWorktree {
            path: "/repo-feature".into(),
            branch: "late".into(),
            ..Default::default()
        });
        app.replace_panes(HostId::LOCAL, app.panes.values().cloned().collect());
        let expected = if navigate { "feature" } else { "late" };
        assert_eq!(app.current_worktree().unwrap().1.branch, expected);
        app.replace_panes(HostId::LOCAL, app.panes.values().cloned().collect());
        assert_eq!(app.current_worktree().unwrap().1.branch, expected);
    }
}

#[test]
fn startup_stays_in_agents_when_local_projects_arrive_before_ssh_agents() {
    let mut app = app_on_hosts(vec![Host::local(), far()], Vec::new());
    let local = Snapshot {
        revision: 1,
        generation: 1,
        projects: vec![project("/repo")],
        ..Default::default()
    };
    app.apply_snapshot(HostId::LOCAL, local, UiState::default());
    assert_eq!(app.view, View::Agents);

    let remote = snapshot_with_pane(1, 1, pane("%1", 0));
    app.apply_snapshot(HostId(1), remote, UiState::default());
    assert_eq!(app.view, View::Agents);
    assert!(app.items.contains(&TreeItem::Pane(remote_key("%1"))));
}

fn project(root: &str) -> CachedProject {
    CachedProject {
        host: HostId::LOCAL,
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
    app.hosts[0].ui_state.projects = roots.iter().map(|root| (*root).to_string()).collect();
    app.view = View::Projects;
    app.rebuild_items();
    app.select_cursor(first_pane(&app.items).unwrap_or(0), false);
    app
}

fn project_roots(app: &App) -> Vec<String> {
    let mut roots: Vec<_> = app
        .items
        .iter()
        .filter_map(|item| match item {
            TreeItem::Worktree(checkout) => Some(checkout.root.clone()),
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
    app.select_item(TreeItem::Worktree(checkout("/repo/b", "/repo/b")));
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
    app.select_item(TreeItem::Worktree(checkout("/repo/b", "/repo/b")));
    assert_eq!(app.current_worktree().unwrap().0.root, "/repo/b");
    app.projects[1].worktrees[0].dirty = true;
    app.replace_panes(HostId::LOCAL, Vec::new());
    assert_eq!(app.current_worktree().unwrap().0.root, "/repo/b");
}

#[test]
fn forgetting_a_project_removes_it_and_persists() {
    let mut app = app_with_projects(Vec::new(), &["/repo/a", "/repo/b"]);
    assert!(app.forget_projects(&app.target_checkouts()));
    assert_eq!(project_roots(&app), ["/repo/b"]);
    assert_eq!(app.hosts[0].ui_state.projects, ["/repo/b"]);
    assert_eq!(app.current_worktree().unwrap().0.root, "/repo/b");
    assert!(
        !app.pending_forgotten
            .contains(&checkout("/repo/a", "/repo/a"))
    );
    assert!(app.forget_projects(&app.target_checkouts()));
    assert!(project_roots(&app).is_empty());
    assert!(!app.forget_projects(&app.target_checkouts()));
}

fn session(name: &str, path: &str) -> (HostId, CachedSession) {
    (
        HostId::LOCAL,
        CachedSession {
            name: name.to_string(),
            path: path.to_string(),
            checkout: path.to_string(),
            project_root: path.to_string(),
        },
    )
}

fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Effect {
    let (tx, _rx) = mpsc::channel();
    app.handle_key(KeyEvent::new(code, modifiers), &tx)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        press(app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
}

#[test]
fn a_session_without_agents_keeps_its_checkout_active_and_enter_opens_it() {
    let mut app = app_with_projects(Vec::new(), &["/repo/a", "/repo/b"]);
    app.projects.push(project("/notes"));
    app.sessions = vec![session("b", "/repo/b"), session("notes", "/notes")];
    app.rebuild_items();
    // An unremembered folder is listed while its session runs.
    assert_eq!(
        app.items,
        [
            TreeItem::Worktree(checkout("/repo/b", "/repo/b")),
            TreeItem::Worktree(checkout("/notes", "/notes")),
            TreeItem::SectionSpacer,
            TreeItem::SectionHeader(Section::new(Kind::Idle), 1),
            TreeItem::Worktree(checkout("/repo/a", "/repo/a")),
        ]
    );
    app.select_item(TreeItem::Worktree(checkout("/repo/b", "/repo/b")));
    assert!(matches!(
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE),
        Effect::Redraw
    ));
    let opening = PlaceKey {
        host: HostId::LOCAL,
        path: "/repo/b".to_string(),
    };
    assert_eq!(app.opening.as_ref(), Some(&opening));
    assert!(app.open_queued);
    // A second Enter waits for the first.
    app.open_queued = false;
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(!app.open_queued);
}

fn places(recent: &[&str], found: &[&str]) -> std::sync::Arc<Places> {
    std::sync::Arc::new(Places {
        recent: recent.iter().map(|dir| dir.to_string()).collect(),
        found: found.iter().map(|dir| dir.to_string()).collect(),
    })
}

#[test]
fn finder_navigation_uses_the_latest_query_in_a_burst() {
    let mut app = app_with_panes(vec![]);
    let mut dirs = places(&[], &["/bee", "/beet"]);
    std::sync::Arc::get_mut(&mut dirs)
        .unwrap()
        .found
        .extend((0..1000).map(|i| format!("/bread/{i}")));
    let (tx, _rx) = mpsc::channel();
    app.search_tx = Some(tx);
    app.places.insert(HostId::LOCAL, dirs);
    app.open_finder();
    type_text(&mut app, "bee");
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(app.items.len(), 2);
    assert_eq!(app.item_path(&app.items[1]).as_deref(), Some("/beet"));
    assert_eq!(app.cursor, 1);
    assert!(!app.finish_search(false));
}

#[test]
fn the_list_starts_on_the_agent_opened_last_even_from_a_finder_row() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    app.select_item(TreeItem::Pane(key("%1")));
    app.open_finder();
    // The finder's cursor is on whatever row matched, not on the agent.
    app.cursor = app.items.len() - 1;
    app.select_opened(&key("%2"));
    assert!(app.finder.is_none());
    assert_eq!(
        app.current_view_state().pane,
        Some(Selection {
            host: String::new(),
            key: "%2".into()
        })
    );
}

#[test]
fn terminal_caret_rests_on_the_selected_row_or_the_finder_cursor() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    let caret = |app: &mut App| {
        let mut grid = smelt_term::grid::Grid::new(40, 8);
        render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 40, 8)), app);
        grid.terminal_cursor_position()
    };
    let row = |app: &App| (app.cursor - app.top) as u16 + 1;
    press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(caret(&mut app), Some((0, row(&app))));

    app.open_finder();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(caret(&mut app), Some((0, row(&app))));

    press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
    type_text(&mut app, "ab");
    assert_eq!(caret(&mut app), Some((5, 0)));
}

#[test]
fn esc_in_the_finder_makes_keys_act_on_the_row_until_i_types_again() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    app.open_finder();
    let first = app.cursor;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    let finder = app.finder.as_ref().unwrap();
    assert!(finder.keys);
    assert_eq!(finder.query, "");
    assert_ne!(app.cursor, first);

    press(&mut app, KeyCode::Char('i'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    let finder = app.finder.as_ref().unwrap();
    assert!(!finder.keys);
    assert_eq!(finder.query, "j");
}

#[test]
fn keys_on_a_found_row_do_what_they_do_on_it_in_its_own_view() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    app.switch_view(View::Projects);
    app.open_finder();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.select_item(TreeItem::Pane(key("%2")));
    let on_the_agent = |app: &App| assert_eq!(app.items[app.cursor], TreeItem::Pane(key("%2")));

    // Space and s act on the agent, as in Agents, and the cursor stays on it.
    press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    assert_eq!(app.panes[&key("%2")].status, PaneStatus::Unread);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
    assert!(app.panes[&key("%2")].stashed);
    on_the_agent(&app);

    // The keys that move between sections do nothing.
    press(&mut app, KeyCode::Char(']'), KeyModifiers::NONE);
    on_the_agent(&app);

    // dd kills the agent; it never deletes the checkout, as it would in
    // Projects.
    type_text(&mut app, "dd");
    assert!(app.confirmation.is_none());
    assert!(app.pending_kills.contains_key(&key("%2")));
    assert!(!app.items.contains(&TreeItem::Pane(key("%2"))));
}

#[test]
fn a_found_dormant_workspace_can_be_copied_forgotten_and_restored_by_actions() {
    let mut app = app_with_dormant(&["work"]);
    app.open_finder();
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    app.select_item(TreeItem::Dormant(dormant_key("work")));
    let target = app.action_target(Checkout::Selected).unwrap();
    assert_eq!(
        (target.path.as_str(), target.dormant.as_deref()),
        ("/repo", Some("work"))
    );

    // A directory whose workspace is dormant gets that workspace back
    // before an action opens a window there.
    app.items = vec![TreeItem::Place(PlaceKey {
        host: HostId::LOCAL,
        path: "/repo".into(),
    })];
    app.cursor = 0;
    let target = app.action_target(Checkout::Selected).unwrap();
    assert_eq!(target.dormant.as_deref(), Some("work"));

    app.refresh_items();
    app.select_item(TreeItem::Dormant(dormant_key("work")));
    type_text(&mut app, "dd");
    assert_eq!(
        app.workspace_changes,
        [(dormant_key("work"), WorkspaceChange::Forget)]
    );
}

#[test]
fn a_found_directory_is_a_target_for_actions_in_its_project_or_on_its_own() {
    let mut app = app_with_panes(Vec::new());
    let mut known = project("/srv");
    known.worktrees.push(CachedWorktree {
        path: "/srv/feature".into(),
        branch: "feature".into(),
        ..Default::default()
    });
    app.projects = vec![known];
    for (path, root, branch) in [
        ("/srv/feature", "/srv", "feature"),
        ("/tmp/scratch", "/tmp/scratch", ""),
    ] {
        app.items = vec![TreeItem::Place(PlaceKey {
            host: HostId::LOCAL,
            path: path.into(),
        })];
        app.cursor = 0;
        let target = app.action_target(Checkout::Selected).unwrap();
        assert_eq!(
            (
                target.path.as_str(),
                target.root.as_str(),
                target.branch.as_str()
            ),
            (path, root, branch)
        );
    }
}

#[test]
fn a_second_esc_in_the_finder_goes_back_to_the_list_or_quits_when_agent_mux_opened_in_it() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    app.select_item(TreeItem::Pane(key("%2")));
    app.open_finder();
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.finder.is_some());
    assert!(matches!(
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE),
        Effect::Redraw
    ));
    assert!(app.finder.is_none());
    assert_eq!(app.items.get(app.cursor), Some(&TreeItem::Pane(key("%2"))));

    app.start_in_finder();
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE),
        Effect::Quit
    ));
}

#[test]
fn the_finder_lists_places_by_recency_then_agents_and_each_directory_once() {
    let mut agent = pane("%1", 1);
    agent.project_root = "/repo/a".to_string();
    agent.checkout = "/repo/a".to_string();
    agent.path = "/repo/a".to_string();
    let mut app = app_with_projects(vec![agent], &["/repo/a", "/repo/b"]);
    app.places.insert(
        HostId::LOCAL,
        places(&["/repo/b", "/old/b-side"], &["/repo/a", "/srv/bee"]),
    );
    let before = app.items.get(app.cursor).cloned();
    press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
    assert!(app.places_wanted);
    let place = |path: &str| {
        TreeItem::Place(PlaceKey {
            host: HostId::LOCAL,
            path: path.to_string(),
        })
    };
    assert_eq!(
        app.items,
        [
            TreeItem::Worktree(checkout("/repo/b", "/repo/b")),
            place("/old/b-side"),
            TreeItem::Worktree(checkout("/repo/a", "/repo/a")),
            place("/srv/bee"),
            TreeItem::AgentsDivider,
            TreeItem::Pane(key("%1")),
        ]
    );
    // Moving down passes over the line above the agents.
    app.cursor = 3;
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(app.cursor, 5);
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.cursor, 3);
    app.cursor = 0;
    type_text(&mut app, "bee");
    assert_eq!(app.items, [place("/srv/bee")]);
    let mut highlights =
        crate::finder::Highlights::new(&app.finder.as_ref().unwrap().search.displayed);
    assert_eq!(
        highlights.indices(&app.found_text(&app.items[0])),
        [5, 6, 7]
    );
    press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
    type_text(&mut app, "b");
    assert_eq!(
        app.items[0],
        TreeItem::Worktree(checkout("/repo/b", "/repo/b"))
    );
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        app.opening.as_ref().map(|place| place.path.as_str()),
        app.item_path(&app.items[1]).as_deref()
    );
    app.opening = None;
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.finder.is_none());
    assert_eq!(app.items.get(app.cursor).cloned(), before);
}

#[test]
fn finder_rows_show_another_hosts_name_and_an_agents_window() {
    let mut app = two_host_app();
    let mut agent = pane("%1", 1);
    agent.host = HostId(1);
    agent.checkout = "/srv/app".to_string();
    agent.window = "2".to_string();
    agent.window_name = "claude".to_string();
    app.panes.insert(agent.key(), agent.clone());
    assert_eq!(
        app.found_text(&TreeItem::Pane(agent.key())),
        "far:/srv/app  2:claude"
    );
}

#[test]
fn a_finder_query_that_starts_with_a_machine_keeps_its_rows() {
    let mut app = two_host_app();
    app.places
        .insert(HostId::LOCAL, places(&["/app", "/lib"], &[]));
    app.places.insert(HostId(1), places(&["/app", "/lib"], &[]));
    app.open_finder();
    let hosts = |app: &App| -> Vec<HostId> {
        app.items
            .iter()
            .filter_map(|item| app.item_place(item))
            .map(|place| place.host)
            .collect()
    };
    type_text(&mut app, "far:");
    assert!(!app.items.is_empty());
    assert!(hosts(&app).iter().all(|host| *host == HostId(1)));
    type_text(&mut app, "app");
    assert_eq!(
        app.items[0],
        TreeItem::Place(PlaceKey {
            host: HostId(1),
            path: "/app".into(),
        })
    );
    assert!(hosts(&app).iter().all(|host| *host == HostId(1)));
    press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut app, "elsewhere:app");
    assert!(app.items.is_empty(), "an unknown machine is plain text");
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
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
    app
}

#[test]
fn checkout_rows_target_directories_without_listing_agents() {
    let mut agent = pane("%1", 0);
    agent.project_root = "/repo".into();
    agent.checkout = "/repo/.worktrees/feature".into();
    agent.git_branch = "feature".into();
    let mut app = checkout_app(vec![agent]);
    assert!(app.find_pane(&key("%1")).is_none());
    assert!(pane_ids(&app).is_empty());
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
    assert_eq!(app.action_target(Checkout::Selected).unwrap().path, "/repo");
    app.select_item(TreeItem::Worktree(checkout(
        "/repo",
        "/repo/.worktrees/feature",
    )));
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
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
    assert!(!app.forget_projects(&app.target_checkouts()));
}

#[test]
fn checkout_selection_survives_refresh_and_agent_exit() {
    let mut app = checkout_app(Vec::new());
    app.select_item(TreeItem::Worktree(checkout(
        "/repo",
        "/repo/.worktrees/feature",
    )));
    app.refresh_items();
    assert_eq!(app.current_worktree().unwrap().1.branch, "feature");
    app.save_state();
    app.focus_startup_session();
    assert_eq!(app.current_worktree().unwrap().1.branch, "feature");
    let mut agent = pane("%1", 0);
    agent.checkout = "/repo/.worktrees/feature".into();
    agent.project_root = "/repo".into();
    app.replace_panes(HostId::LOCAL, vec![agent]);
    app.replace_panes(HostId::LOCAL, Vec::new());
    assert_eq!(app.current_worktree().unwrap().1.branch, "feature");
    app.projects[0].worktrees.pop();
    app.replace_panes(HostId::LOCAL, Vec::new());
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
    assert!(matches!(app.handle_key(space, &tx), Effect::Redraw));
    let rows = screen(&mut app);
    assert!(rows[8].starts_with("─ <space>… ─"), "{rows:#?}");
    assert_eq!(rows[9], "  ff  find files");
    assert_eq!(rows[10], "  fF  find in main");
    assert_eq!(rows[11], "  gd  review changes");
    let esc = KeyEvent::from(KeyCode::Esc);
    assert!(matches!(app.handle_key(esc, &tx), Effect::Redraw));
    assert!(app.pending.is_empty());
    assert!(
        !screen(&mut app)
            .iter()
            .any(|row| row.contains("find files"))
    );
    // A count is given up the same way; then Esc quits.
    app.handle_key(KeyEvent::from(KeyCode::Char('3')), &tx);
    assert!(matches!(app.handle_key(esc, &tx), Effect::Redraw));
    assert_eq!(app.count, 0);
    assert!(matches!(app.handle_key(esc, &tx), Effect::Quit));
}

#[test]
fn dd_asks_before_deleting_the_selected_worktree() {
    let (tx, _rx) = mpsc::channel();
    let feature = TreeItem::Worktree(checkout("/repo", "/repo/.worktrees/feature"));
    let mut agent = pane("%1", 0);
    agent.project_root = "/repo".into();
    agent.checkout = "/repo/.worktrees/feature".into();
    let mut app = checkout_app(vec![agent]);
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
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
    assert!(matches!(app.handle_key(d, &tx), Effect::Redraw));
    assert!(app.confirmation.is_none());
    assert!(matches!(app.handle_key(d, &tx), Effect::Redraw));
    let Some(Confirmation::Remove {
        worktrees,
        projects,
    }) = &app.confirmation
    else {
        panic!("asks to delete the worktree");
    };
    assert_eq!(worktrees.len(), 1);
    assert_eq!(worktrees[0].path, "/repo/.worktrees/feature");
    assert!(projects.is_empty());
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
    assert!(app.panes.contains_key(&key("%1")));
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
    assert!(matches!(app.handle_key(d, &tx), Effect::Redraw));
    assert!(app.confirmation.is_none());
    assert!(project_roots(&app).is_empty());
    assert!(app.hosts[0].ui_state.projects.is_empty());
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
    assert_eq!(
        app.usual_agent(&checkout("/a", "/a")).as_deref(),
        Some("smelt")
    );
    assert_eq!(
        app.usual_agent(&checkout("/b", "/b")).as_deref(),
        Some("codex")
    );
    // A project without agents uses the agent most used anywhere.
    assert_eq!(
        app.usual_agent(&checkout("/new", "/new")).as_deref(),
        Some("smelt")
    );
    app.select_item(TreeItem::Pane(key("%1")));
    assert_eq!(
        app.action_target(Checkout::Selected)
            .unwrap()
            .agent
            .as_deref(),
        Some("claude")
    );
    app.panes.clear();
    assert_eq!(app.usual_agent(&checkout("/a", "/a")), None);
}

#[test]
fn linked_only_actions_do_not_run_on_the_main_checkout() {
    let (tx, _rx) = mpsc::channel();
    let mut app = checkout_app(Vec::new());
    let mut config = Config::default();
    config.actions.insert(
        "x".into(),
        agent_mux_config::ActionConfig {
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
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
    assert!(matches!(app.handle_key(x, &tx), Effect::None));
    assert!(app.confirmation.is_none());
    app.select_item(TreeItem::Worktree(checkout(
        "/repo",
        "/repo/.worktrees/feature",
    )));
    app.handle_key(x, &tx);
    assert!(app.confirmation.is_some());
}

#[test]
fn agents_and_terminals_open_in_the_selected_checkout_or_shifted_in_main() {
    let (tx, _rx) = mpsc::channel();
    let press = |ch| KeyEvent::from(KeyCode::Char(ch));
    let mut feature = pane("%1", 0);
    feature.project_root = "/repo".into();
    feature.checkout = "/repo/.worktrees/feature".into();
    let mut second = feature.clone();
    second.pane_id = PaneId::parse("%2").unwrap();
    second.order = 1;
    let mut other = pane("%3", 2);
    other.project_root = "/site".into();
    other.checkout = "/site".into();
    let mut app = checkout_app(vec![feature, second, other]);
    app.switch_view(View::Agents);
    app.select_item(TreeItem::Pane(key("%2")));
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
    app.handle_key(press('{'), &tx);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    app.handle_key(press('}'), &tx);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%3");
    app.handle_key(press('{'), &tx);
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
    let urgent = app.most_urgent_agent(&checkout("/repo", "/repo/.worktrees/feature"));
    assert_eq!(urgent.unwrap().pane_id.as_str(), "%2");
    assert!(app.most_urgent_agent(&checkout("/repo", "/repo")).is_none());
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
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
    let mut grid = smelt_term::grid::Grid::new(40, 6);
    render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 40, 6)), &mut app);
    let line = |row| {
        (0..40)
            .map(|col| grid.cell(col, row).symbol.as_str())
            .collect::<String>()
    };
    assert!(line(1).starts_with("   repo"), "{:?}", line(1));
    assert!(line(2).starts_with("   ● feature"), "{:?}", line(2));
    assert_eq!(
        grid.cell(3, 2).style.fg,
        Some(Color::Rgb {
            r: 155,
            g: 155,
            b: 245
        })
    );
}

#[test]
fn checkouts_without_agents_stay_with_their_project() {
    let row = |path: &str| TreeItem::Worktree(checkout("/repo", path));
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
            row("/repo"),
            row("/repo/.worktrees/feature"),
            row("/repo/.worktrees/spike"),
        ]
    );
    app.panes.get_mut(&key("%1")).unwrap().stashed = true;
    app.rebuild_items();
    for path in [
        "/repo",
        "/repo/.worktrees/feature",
        "/repo/.worktrees/spike",
    ] {
        assert_eq!(app.item_section(&row(path)), Some(STASHED));
    }
    app.panes.clear();
    app.rebuild_items();
    assert_eq!(app.items, [TreeItem::SectionHeader(IDLE, 3)]);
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
    app.select_item(TreeItem::Worktree(checkout(
        "/repo",
        "/repo/.worktrees/feature",
    )));
    app.projects[0].worktrees.truncate(1);
    app.replace_panes(HostId::LOCAL, vec![other]);
    assert_eq!(
        app.items[app.cursor],
        TreeItem::Worktree(checkout("/repo", "/repo"))
    );
    assert_eq!(app.expanded_section, Some(IDLE));
}

#[test]
fn running_action_keeps_its_checkout_in_place_until_done() {
    let feature = TreeItem::Worktree(checkout("/repo", "/repo/.worktrees/feature"));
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
        checkout: checkout("/repo", "/repo/.worktrees/feature"),
        section: None,
        description: "delete worktree".into(),
    });
    app.panes.remove(&key("%1"));
    app.refresh_items();
    assert_eq!((app.cursor, &app.items[app.cursor]), (cursor, &feature));
    assert!(app.action_target(Checkout::Selected).is_some());
    let mut config = Config::default();
    config.actions.insert(
        "x".into(),
        agent_mux_config::ActionConfig {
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
    app.finish_action(&checkout("/repo", "/repo/.worktrees/feature"));
    assert_eq!(
        app.items[app.cursor],
        TreeItem::Worktree(checkout("/repo", "/repo/.worktrees/spike"))
    );
}

#[test]
fn checkout_sections_follow_their_agents() {
    let (tx, _rx) = mpsc::channel();
    let press = |ch| KeyEvent::from(KeyCode::Char(ch));
    let row = |path: &str| TreeItem::Worktree(checkout("/repo", path));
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
    app.select_item(row("/repo"));
    assert_eq!(
        app.items,
        [
            row("/repo"),
            row("/repo/.worktrees/spike"),
            TreeItem::SectionSpacer,
            TreeItem::SectionHeader(STASHED, 1),
        ]
    );
    // Without its main checkout, a section names the project above the worktree.
    app.select_item(row("/repo/.worktrees/feature"));
    assert!(app.items.ends_with(&[
        TreeItem::ProjectHeader(checkout("/repo", "/repo")),
        row("/repo/.worktrees/feature"),
    ]));
    app.select_item(row("/repo"));
    app.handle_key(press('s'), &tx);
    assert!(app.panes[&key("%1")].stashed);
    app.select_item(row("/repo/.worktrees/feature"));
    assert_eq!(app.expanded_section, Some(STASHED));
    assert!(
        app.items
            .windows(2)
            .any(|pair| pair == [row("/repo"), row("/repo/.worktrees/feature")])
    );
    app.handle_key(press('s'), &tx);
    assert!(!app.panes[&key("%2")].stashed);
    assert_eq!(app.items[app.cursor], row("/repo/.worktrees/feature"));
    assert_eq!(app.item_section(&app.items[app.cursor]), None);
    app.select_item(row("/repo/.worktrees/spike"));
    assert!(matches!(app.handle_key(press('s'), &tx), Effect::None));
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
fn checkout_identity_survives_worktrees_coming_and_going() {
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
            TreeItem::SectionHeader(IDLE, 1),
            TreeItem::Worktree(checkout("/repo", "/repo"))
        ]
    );
    app.projects[0].worktrees.push(CachedWorktree {
        path: "/repo-feature".into(),
        branch: "feature".into(),
        ..Default::default()
    });
    app.replace_panes(HostId::LOCAL, Vec::new());
    assert_eq!(
        app.items[2],
        TreeItem::Worktree(checkout("/repo", "/repo-feature"))
    );
    let grouped = rows(&mut app);
    assert!(grouped[1].starts_with("repo") && grouped[1].contains("main"));
    assert!(grouped[2].starts_with("feature"));
    assert_eq!(app.current_worktree().unwrap().1.path, "/repo");
    app.projects[0].worktrees.pop();
    app.replace_panes(HostId::LOCAL, Vec::new());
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
        .checkout_rows(&checkout("/repo", feature_path))
        .iter()
        .map(|pane| pane.pane_id.to_string())
        .collect();
    assert_eq!(ids, ["%2"]);
    app.select_item(TreeItem::Worktree(checkout("/repo", feature_path)));
    assert_eq!(
        app.summary_request(),
        Some(summary::Request {
            host: Host::local(),
            path: feature_path.into(),
            base: Some("main".into()),
        })
    );
    let commit = |subject: &str| agent_mux_core::summary::Commit {
        hash: "abc1234".into(),
        subject: subject.into(),
        age: "2 hours ago".into(),
        unpushed: false,
    };
    app.summaries.insert(
        (HostId::LOCAL, feature_path.into()),
        Summary {
            changes: (0..30)
                .map(|i| agent_mux_core::summary::Change {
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
        rows[agents + 1].contains(&pane_label(&app.panes[&key("%2")])),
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
    assert!(matches!(agent, Some(Hit::Agent(id)) if id == key("%2")));

    // The main checkout lists recent commits and marks the unpushed ones.
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));
    assert_eq!(app.summary_request().unwrap().base, None);
    app.summaries.insert(
        (HostId::LOCAL, "/repo".into()),
        Summary {
            commits: vec![
                agent_mux_core::summary::Commit {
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
        host: HostId::LOCAL,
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
        [TreeItem::Worktree(checkout("/notes", "/notes"))]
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
    app.replace_panes(HostId::LOCAL, Vec::new());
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
    app.select_item(TreeItem::Worktree(checkout("/repo/b", "/repo/b")));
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
    app.select_item(TreeItem::Worktree(checkout("/repo/a", "/repo/a")));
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
        row: app.find_pane(&key("%2")).unwrap() as u16 + 1,
        modifiers: KeyModifiers::NONE,
    };
    let generation = app.preview_gen;
    assert!(matches!(
        app.handle_mouse(&mut surface, mouse),
        Effect::None
    ));
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    assert_eq!(app.preview_gen, generation);
    assert!(matches!(
        app.handle_mouse(&mut surface, mouse),
        Effect::None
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
        Effect::None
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
            &app.panes[&key("%1")],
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
    let busy = &app.panes[&key("%1")];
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
fn rows_show_a_worktree_marker_or_an_italic_slug() {
    let mut at_root = pane("%1", 0);
    at_root.provider = "smelt".into();
    at_root.project_root = "/workspace".into();
    at_root.slug = "fix-login".into();
    let mut in_worktree = pane("%2", 1);
    in_worktree.provider = "smelt".into();
    in_worktree.path = "/workspace-feature".into();
    in_worktree.short_path = "workspace-feature".into();
    in_worktree.project_root = "/workspace".into();
    in_worktree.slug = "add-search".into();
    // Stashed rows keep the color, so stashed work stands out too.
    in_worktree.stashed = true;
    let app = app_with_panes(vec![at_root, in_worktree]);
    let styles = |id: &str, text: &str, selected| {
        let mut grid = smelt_term::grid::Grid::new(60, 1);
        render_pane_row(
            &mut grid.slice_mut(Rect::new(0, 0, 60, 1)),
            0,
            60,
            &app.panes[&key(id)],
            selected,
            &app,
        );
        let cells: Vec<_> = (0..60).map(|x| grid.cell(x, 0)).collect();
        let text: Vec<char> = text.chars().collect();
        cells
            .windows(text.len())
            .find(|window| {
                window
                    .iter()
                    .zip(&text)
                    .all(|(cell, ch)| cell.symbol == *ch)
            })
            .map(|window| {
                window
                    .iter()
                    .map(|cell| (cell.style.fg, cell.style.italic))
                    .collect::<Vec<_>>()
            })
    };

    assert_eq!(
        styles("%1", "fix-login", false),
        Some(vec![(Some(Color::DarkGrey), true); 9])
    );
    assert_eq!(
        styles("%1", "fix-login", true),
        Some(vec![(Some(Color::White), true); 9])
    );
    assert_eq!(
        styles("%2", "⎇ workspace-feature", false),
        Some(vec![(Some(WORKTREE_COLOR), false); 19])
    );
    assert_eq!(styles("%2", "add-search", false), None);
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
        Effect::Redraw
    ));
    assert!(surface.active_split().is_some());
    assert!(matches!(
        app.handle_mouse(
            &mut surface,
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 4,
                row: app.find_pane(&key("%2")).unwrap() as u16 + 1,
                ..mouse
            }
        ),
        Effect::None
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
        .position(|item| matches!(item, TreeItem::SectionHeader(STASHED, _)))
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
        Effect::None
    ));
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    assert!(matches!(
        app.handle_mouse(&mut surface, mouse),
        Effect::Redraw
    ));
    assert_eq!(app.expanded_section, Some(STASHED));
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%3");
    render(&mut surface, &mut app, &mut Vec::new()).unwrap();
    assert!(matches!(
        app.handle_mouse(&mut surface, mouse),
        Effect::Redraw
    ));
    assert_eq!(app.expanded_section, None);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    render(&mut surface, &mut app, &mut Vec::new()).unwrap();
    let busy_row = app
        .items
        .iter()
        .position(|item| matches!(item, TreeItem::SectionHeader(PARKED, _)))
        .unwrap() as u16;
    assert!(matches!(
        app.handle_mouse(
            &mut surface,
            MouseEvent {
                row: busy_row + 1,
                ..mouse
            }
        ),
        Effect::Redraw
    ));
    assert_eq!(app.expanded_section, Some(PARKED));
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
        Effect::Redraw
    ));
}

#[test]
fn collapse_requires_destination_for_mouse_and_keyboard() {
    let (tx, _rx) = mpsc::channel();
    for section in [PARKED, STASHED] {
        let mut first = parked("%1", 0);
        first.stashed = section == STASHED;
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
        click_title(&mut app, PARKED);
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
        assert_eq!(app.expanded_section, Some(STASHED));
        assert!(matches!(
            app.handle_key(KeyEvent::from(KeyCode::Left), &tx),
            Effect::Redraw
        ));
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
        assert_eq!(app.expanded_section, Some(PARKED));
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
        assert!(matches!(app.toggle_parking(), Effect::None));
        assert!(app.panes[&key("%1")].parked_since.is_none());
    }
}

#[test]
fn parking_only_session_keeps_it_accessible() {
    let mut p = pane_at("%1", 0, "/repo", 100);
    p.status = PaneStatus::Busy;
    let mut app = app_with_panes(vec![p]);
    assert!(matches!(app.toggle_parking(), Effect::Redraw));
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    assert_eq!(pane_section(&app.panes[&key("%1")]), Some(PARKED));
    assert!(matches!(app.toggle_parking(), Effect::Redraw));
    assert_eq!(pane_section(&app.panes[&key("%1")]), None);
}

#[test]
fn working_agents_stay_in_place_until_parked() {
    for status in [PaneStatus::Busy, PaneStatus::Waiting] {
        let mut p = pane_at("%1", 0, "/repo", 100);
        p.status = status;
        let app = app_with_panes(vec![p]);
        assert_eq!(pane_section(&app.panes[&key("%1")]), None);
    }
    let mut p = pane_at("%1", 0, "/repo", 100);
    p.status = PaneStatus::Waiting;
    let mut app = app_with_panes(vec![p]);
    assert!(matches!(app.toggle_parking(), Effect::Redraw));
    assert_eq!(pane_section(&app.panes[&key("%1")]), Some(PARKED));
}

#[test]
fn parking_unread_waiting_session_reads_it() {
    let mut p = pane_at("%1", 0, "/repo", 100);
    p.status = PaneStatus::WaitingUnread;
    let epoch = p.park_epoch;
    let mut app = app_with_panes(vec![p]);
    assert!(matches!(app.toggle_parking(), Effect::Redraw));
    assert_eq!(app.panes[&key("%1")].status, PaneStatus::Waiting);
    assert_eq!(app.hosts[0].ui_state.panes["%1"].read_epoch, epoch);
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
        &app.panes[&key("%1")],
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
    app.toggle_parking();
    let state = app.hosts[0].ui_state.clone();
    agent_mux_core::state::apply_pane_ui_state(&mut p, &state.panes["%1"]);
    assert!(p.parked_since.is_some());
    p.park_epoch = Some(p.park_epoch.unwrap() + chrono::Duration::seconds(1));
    agent_mux_core::state::apply_pane_ui_state(&mut p, &state.panes["%1"]);
    assert!(p.parked_since.is_none());
}

#[test]
fn startup_prioritizes_unread_without_marking_it_read() {
    let first = pane_at("%1", 0, "/repo", 200);
    let mut unread = pane_at("%2", 1, "/repo", 100);
    unread.status = PaneStatus::Unread;
    let mut app = app_with_panes(vec![first, unread]);
    app.view_state.pane = Some(Selection {
        host: String::new(),
        key: "%1".into(),
    });
    app.focus_startup_session();
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    assert_eq!(app.panes[&key("%2")].status, PaneStatus::Unread);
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
        app.view_state.pane = Some(Selection {
            host: String::new(),
            key: saved.into(),
        });
        app.focus_startup_session();
        assert_eq!(app.current_pane().unwrap().pane_id.as_str(), selected);
    }
}

#[test]
fn the_last_agent_of_a_host_that_answers_late_is_selected_unless_the_cursor_moved() {
    let (tx, _rx) = mpsc::channel();
    let remote = || {
        let mut remote = pane("%7", 2);
        remote.host = HostId(1);
        remote.target = "far:1.0".into();
        vec![remote]
    };
    for moved in [false, true] {
        let mut app = app_on_hosts(
            vec![Host::local(), far()],
            vec![pane("%1", 0), pane("%2", 1)],
        );
        app.view_state.pane = Some(Selection {
            host: "far".into(),
            key: "%7".into(),
        });
        app.focus_startup_session();
        assert_eq!(app.current_pane().unwrap().key(), key("%1"));
        if moved {
            app.handle_key(KeyEvent::from(KeyCode::Char('j')), &tx);
        }
        app.replace_panes(HostId(1), remote());
        let expected = if moved { key("%2") } else { remote_key("%7") };
        assert_eq!(
            app.current_pane().unwrap().key(),
            expected,
            "moved: {moved}"
        );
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
    app.replace_panes(HostId::LOCAL, vec![pane("%1", 0), completed]);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
}

#[test]
fn first_loaded_snapshot_prioritizes_unread_session() {
    let mut app = app_with_panes(Vec::new());
    let mut unread = pane("%2", 1);
    unread.status = PaneStatus::Unread;
    app.replace_panes(HostId::LOCAL, vec![pane("%1", 0), unread]);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
}

#[test]
fn first_loaded_snapshot_prioritizes_unread_waiting_session() {
    let mut app = app_with_panes(Vec::new());
    let mut waiting = pane("%2", 1);
    waiting.status = PaneStatus::WaitingUnread;
    let mut read = pane("%3", 2);
    read.status = PaneStatus::Waiting;
    app.replace_panes(HostId::LOCAL, vec![pane("%1", 0), waiting, read]);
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
    app.select_item(TreeItem::Pane(key("%0")));
    let selected = |app: &App| app.current_pane().unwrap().pane_id.to_string();
    app.handle_key(n, &tx);
    assert_eq!(selected(&app), "%1");
    app.handle_key(n, &tx);
    assert_eq!(selected(&app), "%3");
    app.handle_key(n, &tx);
    assert_eq!(selected(&app), "%1");
    app.handle_key(shift_n, &tx);
    assert_eq!(selected(&app), "%3");
    assert_eq!(app.panes[&key("%1")].status, PaneStatus::Unread);
    app.mark_all_read();
    assert!(matches!(app.handle_key(n, &tx), Effect::None));
    assert_eq!(selected(&app), "%3");
}

#[test]
fn space_and_mark_all_read_toggle_waiting_sessions() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    app.panes.get_mut(&key("%1")).unwrap().status = PaneStatus::Waiting;
    app.panes.get_mut(&key("%2")).unwrap().status = PaneStatus::WaitingUnread;

    app.handle_key(KeyEvent::from(KeyCode::Char(' ')), &tx);
    assert_eq!(app.panes[&key("%1")].status, PaneStatus::WaitingUnread);
    app.handle_key(KeyEvent::from(KeyCode::Char(' ')), &tx);
    assert_eq!(app.panes[&key("%1")].status, PaneStatus::Waiting);

    app.mark_all_read();
    assert_eq!(app.panes[&key("%2")].status, PaneStatus::Waiting);
}

#[test]
fn first_loaded_snapshot_keeps_stashed_agents_closed() {
    let mut app = app_with_panes(Vec::new());
    let mut stashed = pane("%1", 0);
    stashed.stashed = true;
    app.replace_panes(HostId::LOCAL, vec![stashed]);
    assert_eq!(app.expanded_section, None);
    assert!(app.current_pane().is_none());
}

#[test]
fn parked_agents_appear_in_collapsed_parked_section() {
    let app = app_with_panes(vec![pane("%1", 0), parked("%2", 1)]);
    assert_eq!(pane_ids(&app), ["%1"]);
    assert_eq!(pane_section(&app.panes[&key("%2")]), Some(PARKED));
    assert!(
        app.items
            .iter()
            .any(|item| matches!(item, TreeItem::SectionHeader(PARKED, 1)))
    );
}

#[test]
fn startup_restores_session_inside_section_before_first_render() {
    for (saved, id, section) in [("%2", "%2", Some(PARKED)), ("%3", "%1", None)] {
        let busy = parked("%2", 1);
        let mut stashed = pane("%3", 2);
        stashed.stashed = true;
        let mut app = app_with_panes(vec![pane("%1", 0), busy, stashed]);
        app.view_state.pane = Some(Selection {
            host: String::new(),
            key: saved.into(),
        });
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
    app.view_state.pane = Some(Selection {
        host: String::new(),
        key: "%99".into(),
    });
    app.focus_startup_session();
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
}

#[test]
fn startup_expands_only_parked_and_selects_first_session() {
    let busy = parked("%1", 0);
    let app = app_with_panes(vec![busy]);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    assert_eq!(app.expanded_section, Some(PARKED));
}

#[test]
fn busy_stashed_sessions_remain_in_stash() {
    let mut stashed = pane("%2", 1);
    stashed.status = PaneStatus::Busy;
    stashed.stashed = true;
    let app = app_with_panes(vec![pane("%1", 0), stashed]);
    assert_eq!(pane_section(&app.panes[&key("%2")]), Some(STASHED));
    assert_eq!(pane_ids(&app), ["%1"]);
}

#[test]
fn sections_expand_on_entry_and_collapse_on_exit_in_both_directions() {
    let (tx, _rx) = mpsc::channel();
    let working = parked("%2", 1);
    let mut stashed = pane("%3", 2);
    stashed.stashed = true;
    let mut app = app_with_panes(vec![pane("%1", 0), working, stashed]);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    assert_eq!(pane_ids(&app), ["%1"]);
    for (key, id, section) in [
        ('j', "%2", Some(PARKED)),
        ('j', "%3", Some(STASHED)),
        ('j', "%1", None),
        ('k', "%3", Some(STASHED)),
        ('k', "%2", Some(PARKED)),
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
    assert_eq!(app.expanded_section, Some(STASHED));
    app.handle_key(KeyEvent::from(KeyCode::Char('s')), &tx);
    assert!(!app.panes[&key("%1")].stashed);
    assert_eq!(app.expanded_section, None);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    assert_eq!(pane_ids(&app), ["%1"]);
}

#[test]
fn selected_agent_stays_in_place_when_it_starts_working() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    let mut busy = pane("%1", 0);
    busy.status = PaneStatus::Busy;
    app.replace_panes(HostId::LOCAL, vec![busy, pane("%2", 1)]);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
    assert_eq!(app.expanded_section, None);
    assert_eq!(pane_ids(&app), ["%1", "%2"]);
}

#[test]
fn completed_parked_session_returns_to_main_list() {
    let mut working = parked("%2", 1);
    let mut app = app_with_panes(vec![pane("%1", 0), working.clone()]);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    let (tx, _rx) = mpsc::channel();
    app.handle_key(KeyEvent::from(KeyCode::Char('j')), &tx);
    assert_eq!(pane_section(app.current_pane().unwrap()), Some(PARKED));
    working.status = PaneStatus::Unread;
    app.replace_panes(HostId::LOCAL, vec![pane("%1", 0), working]);
    assert_eq!(pane_section(&app.panes[&key("%2")]), None);
    assert_eq!(app.panes[&key("%2")].status, PaneStatus::Unread);
    assert_eq!(app.expanded_section, None);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%2");
    assert_eq!(pane_ids(&app), ["%1", "%2"]);
}

#[test]
fn mark_all_read_clears_unread_and_leaves_busy_untouched() {
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    app.panes.get_mut(&key("%1")).unwrap().status = PaneStatus::Unread;
    app.panes.get_mut(&key("%2")).unwrap().status = PaneStatus::Busy;

    app.mark_all_read();

    assert_eq!(app.panes[&key("%1")].status, PaneStatus::Idle);
    assert_eq!(app.panes[&key("%2")].status, PaneStatus::Busy);
}

#[test]
fn space_toggles_idle_and_unread_but_not_busy() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(vec![pane("%1", 0)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert_eq!(app.panes[&key("%1")].status, PaneStatus::Unread);
    assert!(app.hosts[0].ui_state.panes["%1"].forced_unread);
    assert!(app.pending_unread_changes.is_empty());

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert_eq!(app.panes[&key("%1")].status, PaneStatus::Idle);
    // An idle pane read has no mark left.
    assert!(!app.hosts[0].ui_state.panes.contains_key("%1"));
    assert!(app.pending_unread_changes.is_empty());

    app.panes.get_mut(&key("%1")).unwrap().status = PaneStatus::Busy;
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert_eq!(app.panes[&key("%1")].status, PaneStatus::Busy);
}

#[test]
fn emacs_navigation_matches_vim_motions() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1), pane("%3", 2)]);
    let cur = |app: &App| app.current_pane().map(|p| p.pane_id.to_string());

    app.cursor = app.find_pane(&key("%1")).unwrap();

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

#[test]
fn half_page_moves_scroll_the_list_with_the_cursor() {
    let (tx, _rx) = mpsc::channel();
    let mut panes: Vec<Pane> = (1..=20).map(|i| pane(&format!("%{i}"), i)).collect();
    let mut stashed = pane("%21", 21);
    stashed.stashed = true;
    panes.push(stashed);
    let mut app = app_with_panes(panes);
    // Half of the 8 list lines below the tabs.
    app.resize(40, 9);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
    // The selected agent and the screen row the caret rests on.
    let frame = |app: &mut App| {
        let mut grid = smelt_term::grid::Grid::new(40, 9);
        render_sidebar(&mut grid.slice_mut(Rect::new(0, 0, 40, 9)), app);
        let (_, row) = grid.terminal_cursor_position().unwrap();
        (app.current_pane().unwrap().pane_id.to_string(), row)
    };
    let mut seen = vec![frame(&mut app)];
    for ch in ['d', 'd', 'd', 'd', 'd', 'd', 'u', 'u', 'u', 'u', 'u', 'u'] {
        app.handle_key(ctrl(ch), &tx);
        seen.push(frame(&mut app));
    }
    let seen: Vec<_> = seen.iter().map(|(id, row)| (id.as_str(), *row)).collect();
    assert_eq!(
        seen,
        [
            ("%1", 2),
            ("%5", 4),
            ("%9", 4),
            ("%13", 4),
            ("%17", 4),
            ("%21", 8),
            ("%21", 8),
            ("%20", 6),
            ("%16", 5),
            ("%12", 5),
            ("%8", 5),
            ("%4", 5),
            ("%1", 2),
        ]
    );
}

/// Presses each character of `keys` as a key.
fn type_keys(app: &mut App, tx: &mpsc::Sender<runtime::Msg>, keys: &str) {
    for key in keys.chars() {
        app.handle_key(KeyEvent::from(KeyCode::Char(key)), tx);
    }
}

#[test]
fn a_visual_range_stashes_every_agent_in_it_and_ends() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1), pane("%3", 2)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();

    type_keys(&mut app, &tx, "vj");
    assert!(app.in_visual(app.find_pane(&key("%1")).unwrap()));
    assert_eq!(app.target_panes(), [key("%1"), key("%2")]);
    type_keys(&mut app, &tx, "s");

    assert!(app.panes[&key("%1")].stashed);
    assert!(app.panes[&key("%2")].stashed);
    assert!(!app.panes[&key("%3")].stashed);
    assert!(app.visual.is_none());
}

#[test]
fn a_visual_range_stays_in_the_section_it_began_in() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(vec![pane("%1", 0), parked("%2", 1), pane("%3", 2)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();

    type_keys(&mut app, &tx, "vG");

    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%3");
    assert_eq!(app.target_panes(), [key("%1"), key("%3")]);
    assert_eq!(app.expanded_section, None);
}

#[test]
fn space_reads_a_range_with_an_unread_agent_and_else_marks_it_unread() {
    let (tx, _rx) = mpsc::channel();
    let mut unread = pane("%1", 0);
    unread.status = PaneStatus::Unread;
    let mut app = app_with_panes(vec![unread, pane("%2", 1)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    let statuses = |app: &App| [app.panes[&key("%1")].status, app.panes[&key("%2")].status];

    type_keys(&mut app, &tx, "vj ");
    assert_eq!(statuses(&app), [PaneStatus::Idle, PaneStatus::Idle]);
    type_keys(&mut app, &tx, "vk ");
    assert_eq!(statuses(&app), [PaneStatus::Unread, PaneStatus::Unread]);
}

#[test]
fn dd_on_a_range_kills_its_agents_only_once_confirmed() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1), pane("%3", 2)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();

    type_keys(&mut app, &tx, "vjdd");
    assert!(matches!(&app.confirmation, Some(Confirmation::Kill(keys)) if keys.len() == 2));
    type_keys(&mut app, &tx, "n");
    assert!(app.confirmation.is_none());
    assert_eq!(app.panes.len(), 3);

    // The cursor stayed on the range's last row.
    type_keys(&mut app, &tx, "vjddy");
    assert_eq!(app.panes.len(), 1);
    assert!(app.panes.contains_key(&key("%1")));
}

/// An agent at a tmux target.
fn pane_in(id: &str, order: usize, session: &str, window: &str, index: &str) -> Pane {
    Pane {
        target: format!("{session}:{window}.{index}"),
        session: session.to_string(),
        window: window.to_string(),
        pane: index.to_string(),
        ..pane(id, order)
    }
}

/// The agents in list order.
fn listed(app: &App) -> Vec<&str> {
    app.items
        .iter()
        .filter_map(|item| match item {
            TreeItem::Pane(key) => Some(key.id.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_moved_range_keeps_its_order_and_stays_selected_within_its_session() {
    let (tx, _rx) = mpsc::channel();
    // Window 9 lists before window 10, and window 3 holds no agent.
    let mut app = app_with_panes(vec![
        pane_in("%1", 0, "a", "2", "1"),
        pane_in("%2", 1, "a", "4", "1"),
        pane_in("%3", 2, "a", "9", "1"),
        pane_in("%4", 3, "a", "10", "1"),
        pane_in("%5", 4, "b", "1", "1"),
    ]);
    app.cursor = app.find_pane(&key("%1")).unwrap();

    type_keys(&mut app, &tx, "VjJ");
    assert_eq!(listed(&app), ["%3", "%1", "%2", "%4", "%5"]);
    assert_eq!(app.target_panes(), [key("%1"), key("%2")]);
    assert_eq!(app.panes[&key("%3")].target, "a:2.1");
    assert_eq!(app.panes[&key("%2")].target, "a:9.1");

    // The next session's agent stops it.
    type_keys(&mut app, &tx, "5J");
    assert_eq!(listed(&app), ["%3", "%4", "%1", "%2", "%5"]);
    type_keys(&mut app, &tx, "5K");
    assert_eq!(listed(&app), ["%1", "%2", "%3", "%4", "%5"]);
    assert_eq!(app.target_panes(), [key("%1"), key("%2")]);
}

#[test]
fn agents_move_within_their_window_and_leave_it_with_all_of_it() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(vec![
        pane_in("%1", 0, "a", "1", "1"),
        pane_in("%2", 1, "a", "1", "2"),
        pane_in("%3", 2, "a", "2", "1"),
    ]);
    app.cursor = app.find_pane(&key("%1")).unwrap();

    type_keys(&mut app, &tx, "J");
    assert_eq!(listed(&app), ["%2", "%1", "%3"]);
    type_keys(&mut app, &tx, "J");
    assert_eq!(listed(&app), ["%3", "%2", "%1"]);
    assert_eq!(app.current_pane().unwrap().pane_id.as_str(), "%1");
}

#[test]
fn snapshots_from_before_a_move_do_not_undo_it_in_the_list() {
    let (tx, _rx) = mpsc::channel();
    let before = [
        pane_in("%1", 0, "a", "1", "1"),
        pane_in("%2", 1, "a", "2", "1"),
    ];
    let snapshot = |generation, panes: &[Pane]| Snapshot {
        revision: generation,
        generation,
        panes: agent_mux_core::state::cache_panes(panes),
        ..Snapshot::default()
    };
    let mut app = app_with_panes(before.to_vec());
    app.cursor = app.find_pane(&key("%1")).unwrap();
    type_keys(&mut app, &tx, "J");
    let after: Vec<Pane> = app.panes.values().cloned().collect();
    app.host_mut(HostId::LOCAL).moving = 1;

    // One arrives during the move, and one after it but from before it.
    assert!(!app.apply_snapshot(HostId::LOCAL, snapshot(1, &before), UiState::default()));
    assert!(!app.finish_move(HostId::LOCAL, Ok(3)));
    assert!(!app.apply_snapshot(HostId::LOCAL, snapshot(2, &before), UiState::default()));
    assert_eq!(listed(&app), ["%2", "%1"]);

    assert!(app.apply_snapshot(HostId::LOCAL, snapshot(3, &after), UiState::default()));
    assert_eq!(listed(&app), ["%2", "%1"]);
}

#[test]
fn esc_ends_a_range_before_it_quits() {
    let (tx, _rx) = mpsc::channel();
    let mut app = app_with_panes(vec![pane("%1", 0), pane("%2", 1)]);
    app.cursor = app.find_pane(&key("%1")).unwrap();
    let esc = KeyEvent::from(KeyCode::Esc);

    type_keys(&mut app, &tx, "vj");
    assert!(matches!(app.handle_key(esc, &tx), Effect::Redraw));
    assert!(app.visual.is_none());
    assert!(matches!(app.handle_key(esc, &tx), Effect::Quit));
}

#[test]
fn dd_on_a_range_of_checkouts_asks_to_delete_its_worktrees_and_forget_its_project() {
    let (tx, _rx) = mpsc::channel();
    let mut app = checkout_app(Vec::new());
    app.projects[0].worktrees.push(CachedWorktree {
        path: "/repo/.worktrees/fix".into(),
        branch: "fix".into(),
        ..CachedWorktree::default()
    });
    app.rebuild_items();
    app.select_item(TreeItem::Worktree(checkout("/repo", "/repo")));

    type_keys(&mut app, &tx, "vGdd");

    let Some(Confirmation::Remove {
        worktrees,
        projects,
    }) = &app.confirmation
    else {
        panic!("asks to delete the worktrees");
    };
    let mut paths: Vec<&str> = worktrees
        .iter()
        .map(|target| target.path.as_str())
        .collect();
    paths.sort();
    assert_eq!(paths, ["/repo/.worktrees/feature", "/repo/.worktrees/fix"]);
    assert_eq!(projects, &[checkout("/repo", "/repo")]);
}

#[test]
fn a_checkout_stays_selected_when_its_action_ends_after_its_last_agent() {
    let mut agent = pane("%1", 0);
    agent.project_root = "/repo".into();
    agent.checkout = "/repo".into();
    let mut app = app_with_projects(vec![agent], &["/repo"]);
    let main = TreeItem::Worktree(checkout("/repo", "/repo"));
    app.select_item(main.clone());
    app.running.push(Running {
        checkout: checkout("/repo", "/repo"),
        section: app.own_section(&checkout("/repo", "/repo")),
        description: "run".into(),
    });
    app.replace_panes(HostId::LOCAL, Vec::new());
    assert_eq!(app.items.get(app.cursor), Some(&main));

    app.finish_action(&checkout("/repo", "/repo"));

    assert_eq!(app.items.get(app.cursor), Some(&main));
    assert_eq!(app.expanded_section, Some(IDLE));
}
