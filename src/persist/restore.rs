use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use ratatui::layout::Direction;
use tokio::sync::{mpsc, Notify};
use tracing::{error, warn};

use crate::events::AppEvent;
use crate::layout::{Node, PaneId, TileLayout};
use crate::pane::PaneState;
use crate::render_signal::RenderSignal;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};
use crate::workspace::SessionUiState;

use super::snapshot::{PaneHistorySnapshot, TabHistorySnapshot};
use super::{
    DirectionSnapshot, LayoutSnapshot, SessionHistorySnapshot, SessionSnapshot, TabSnapshot,
};

struct PaneRestoreStartup<'a> {
    initial_history_ansi: Option<&'a str>,
}

struct RestoreRuntimeContext<'a> {
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'a>,
    restore_processes: bool,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
}

type RestoredSession = (
    Option<SessionUiState>,
    HashMap<TerminalId, TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
);
type RestoredSessionState = (
    SessionUiState,
    Vec<TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
);
type RestoredTab = (
    crate::workspace::Tab,
    HashMap<PaneId, usize>,
    Vec<TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
);
type RestoreFailures<T> = (T, usize);

#[derive(Clone, Copy)]
pub struct RestoreOptions<'a> {
    pub rows: u16,
    pub cols: u16,
    pub scrollback_limit_bytes: usize,
    pub default_shell: &'a str,
    pub shell_mode: crate::config::ShellModeConfig,
    pub pane_term: &'a str,
    pub restore_processes: bool,
}

/// Restore the session state from a snapshot. Panes get a fresh shell or, when enabled,
/// a best-effort relaunch of the saved foreground argv in the saved cwd.
pub fn restore(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    options: RestoreOptions<'_>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoredSession {
    let mut imported_panes = HashMap::new();
    restore_with_imports(
        snapshot,
        history,
        options.rows,
        options.cols,
        options.scrollback_limit_bytes,
        crate::pane::PaneShellConfig::new(options.default_shell, options.shell_mode)
            .with_term(options.pane_term),
        options.restore_processes,
        &mut imported_panes,
        events,
        render_notify,
        render_dirty,
    )
}

#[cfg(unix)]
pub fn restore_handoff(
    snapshot: &SessionSnapshot,
    scrollback_limit_bytes: usize,
    default_shell: &str,
    shell_mode: crate::config::ShellModeConfig,
    pane_term: &str,
    imports: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> std::io::Result<RestoredSession> {
    restore_with_imports_strict(
        snapshot,
        None,
        24,
        80,
        scrollback_limit_bytes,
        crate::pane::PaneShellConfig::new(default_shell, shell_mode).with_term(pane_term),
        true,
        imports,
        events,
        render_notify,
        render_dirty,
    )
}

#[cfg(unix)]
pub fn handoff_pane_aliases(
    snapshot: &SessionSnapshot,
    session: Option<&SessionUiState>,
) -> HashMap<u32, PaneId> {
    let mut aliases = HashMap::new();
    if let Some(session_state) = session {
        for (tab_snap, tab) in snapshot.tabs.iter().zip(&session_state.tabs) {
            let old_ids = collect_snapshot_pane_ids(&tab_snap.layout);
            let new_ids = tab.layout.pane_ids();
            for (old_id, new_id) in old_ids.into_iter().zip(new_ids) {
                if old_id != new_id.raw() {
                    aliases.insert(old_id, new_id);
                }
            }
        }
    }
    aliases
}

#[cfg(unix)]
fn collect_snapshot_pane_ids(node: &LayoutSnapshot) -> Vec<u32> {
    let mut ids = Vec::new();
    collect_snapshot_ids_inner(node, &mut ids);
    ids
}

#[cfg(unix)]
fn collect_snapshot_ids_inner(node: &LayoutSnapshot, ids: &mut Vec<u32>) {
    match node {
        LayoutSnapshot::Pane(id) => ids.push(*id),
        LayoutSnapshot::Split { first, second, .. } => {
            collect_snapshot_ids_inner(first, ids);
            collect_snapshot_ids_inner(second, ids);
        }
    }
}

#[cfg(unix)]
fn restore_with_imports_strict(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'_>,
    restore_processes: bool,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> std::io::Result<RestoredSession> {
    let (restored, failed_imports) = restore_with_imports_and_failures(
        snapshot,
        history,
        rows,
        cols,
        scrollback_limit_bytes,
        shell_config,
        restore_processes,
        imported_panes,
        events,
        render_notify,
        render_dirty,
    );
    if failed_imports > 0 {
        return Err(std::io::Error::other(format!(
            "handoff failed to restore {failed_imports} imported pane runtime(s)"
        )));
    }
    if !imported_panes.is_empty() {
        return Err(std::io::Error::other(format!(
            "handoff import did not consume {} pane runtime(s)",
            imported_panes.len()
        )));
    }
    Ok(restored)
}

fn restore_with_imports(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'_>,
    restore_processes: bool,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoredSession {
    restore_with_imports_and_failures(
        snapshot,
        history,
        rows,
        cols,
        scrollback_limit_bytes,
        shell_config,
        restore_processes,
        imported_panes,
        events,
        render_notify,
        render_dirty,
    )
    .0
}

fn restore_with_imports_and_failures(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'_>,
    restore_processes: bool,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoreFailures<RestoredSession> {
    let mut session = None;
    let mut terminals = HashMap::new();
    let mut terminal_runtimes = HashMap::new();
    let mut failed_imports = 0;
    if !snapshot.tabs.is_empty() {
        let runtime_context = RestoreRuntimeContext {
            scrollback_limit_bytes,
            shell_config,
            restore_processes,
            events: events.clone(),
            render_notify: render_notify.clone(),
            render_dirty: render_dirty.clone(),
        };
        let (restored, session_failed_imports) = restore_session_state(
            snapshot,
            history,
            rows,
            cols,
            &runtime_context,
            imported_panes,
        );
        failed_imports += session_failed_imports;
        if let Some((session_state, restored_terminals, restored_runtimes)) = restored {
            for terminal in restored_terminals {
                terminals.insert(terminal.id.clone(), terminal);
            }
            terminal_runtimes.extend(restored_runtimes);
            session = Some(session_state);
        }
    }
    ((session, terminals, terminal_runtimes), failed_imports)
}

fn restore_session_state(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    runtime_context: &RestoreRuntimeContext<'_>,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
) -> RestoreFailures<Option<RestoredSessionState>> {
    let mut tabs = Vec::new();
    let mut terminals = Vec::new();
    let mut terminal_runtimes = HashMap::new();
    let mut saved_pane_numbers = HashMap::new();
    let mut failed_imports = 0;
    let tab_snaps = &snapshot.tabs;

    for (idx, tab_snap) in tab_snaps.iter().enumerate() {
        let (restored_tab, tab_failed_imports) = restore_tab(
            tab_snap,
            history.and_then(|history| history.tabs.get(idx)),
            idx + 1,
            rows,
            cols,
            runtime_context,
            imported_panes,
        );
        failed_imports += tab_failed_imports;
        let Some((tab, pane_numbers, restored_terminals, restored_runtimes)) = restored_tab else {
            continue;
        };
        saved_pane_numbers.extend(pane_numbers);
        terminals.extend(restored_terminals);
        terminal_runtimes.extend(restored_runtimes);
        tabs.push(tab);
    }

    if tabs.is_empty() {
        return (None, failed_imports);
    }
    let (public_pane_numbers, next_public_pane_number) = restore_public_pane_numbers(
        tabs.iter().flat_map(|tab| tab.layout.pane_ids()),
        &saved_pane_numbers,
        snapshot.next_public_pane_number,
    );

    (
        Some(SessionUiState {
            id: crate::workspace::generate_session_id(),
            custom_name: None,
            identity_cwd: identity_cwd_from_tabs(tab_snaps),
            public_pane_numbers,
            next_public_pane_number,
            active_tab: snapshot.active_tab.min(tabs.len().saturating_sub(1)),
            tabs,
            #[cfg(test)]
            test_runtimes: HashMap::new(),
        })
        .map(|session_state| (session_state, terminals, terminal_runtimes)),
        failed_imports,
    )
}

/// Gives panes their saved numbers. Panes without a usable one, as in a snapshot
/// from an older version, get new numbers.
fn restore_public_pane_numbers(
    pane_ids: impl Iterator<Item = PaneId>,
    saved: &HashMap<PaneId, usize>,
    saved_next: Option<usize>,
) -> (HashMap<PaneId, usize>, usize) {
    let usable = 1..=u32::MAX as usize;
    let mut numbers = HashMap::new();
    let mut used = HashSet::new();
    let mut unnumbered = Vec::new();
    for pane_id in pane_ids {
        match saved.get(&pane_id) {
            Some(&number) if usable.contains(&number) && used.insert(number) => {
                numbers.insert(pane_id, number);
            }
            _ => unnumbered.push(pane_id),
        }
    }
    let highest = used.into_iter().max().unwrap_or(0);
    let mut next = saved_next
        .filter(|next| usable.contains(next))
        .unwrap_or(1)
        .max(highest + 1);
    for pane_id in unnumbered {
        numbers.insert(pane_id, next);
        next += 1;
    }
    (numbers, next)
}

fn identity_cwd_from_tabs(tabs: &[TabSnapshot]) -> PathBuf {
    tabs.first()
        .and_then(|tab| tab.root_pane)
        .and_then(|pane_id| tabs.first()?.panes.get(&pane_id))
        .map(|pane| pane.cwd.clone())
        .or_else(|| {
            tabs.iter()
                .flat_map(|tab| tab.panes.values())
                .next()
                .map(|pane| pane.cwd.clone())
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()))
}

fn restore_tab(
    snap: &TabSnapshot,
    history: Option<&TabHistorySnapshot>,
    number: usize,
    rows: u16,
    cols: u16,
    runtime_context: &RestoreRuntimeContext<'_>,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
) -> RestoreFailures<Option<RestoredTab>> {
    let (node, id_map) = restore_node_remapped(&snap.layout);
    let reverse_id_map: HashMap<PaneId, u32> = id_map
        .iter()
        .map(|(&old_id, &new_id)| (new_id, old_id))
        .collect();
    let pane_ids = collect_pane_ids(&node);

    let mut panes = HashMap::new();
    let mut terminals = Vec::new();
    let mut terminal_runtimes = HashMap::new();
    let mut failed_imports = 0;
    for id in &pane_ids {
        let old_id = reverse_id_map.get(id);
        let saved_pane = old_id.and_then(|old_id| snap.panes.get(old_id));
        let saved_cwd = saved_pane
            .map(|p| p.cwd.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()));

        let cwd = if saved_cwd.exists() {
            saved_cwd
        } else {
            warn!(
                cwd = %saved_cwd.display(),
                "saved pane cwd does not exist, falling back to HOME"
            );
            let home = std::env::var("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("/"));
            if home.exists() {
                home
            } else {
                PathBuf::from("/")
            }
        };

        let saved_label = saved_pane.and_then(|p| p.label.clone());
        let saved_launch_argv = saved_pane.and_then(|p| p.launch_argv.clone());
        let saved_history =
            old_id.and_then(|old_id| history.and_then(|history| history.panes.get(old_id)));
        let startup = pane_restore_startup(saved_history);

        let old_pane_id = reverse_id_map.get(id).copied();
        let imported_runtime = old_pane_id.and_then(|old_id| imported_panes.remove(&old_id));
        let was_imported = imported_runtime.is_some();

        let runtime_result = if let Some(imported) = imported_runtime {
            TerminalRuntime::from_handoff_fd(
                crate::handoff_runtime::ImportedHandoffRuntime {
                    master_fd: imported.master_fd,
                    state: imported.state.with_pane_id(*id),
                    screens: imported.screens,
                },
                runtime_context.scrollback_limit_bytes,
                crate::terminal_theme::TerminalTheme::default(),
                runtime_context.events.clone(),
                runtime_context.render_notify.clone(),
                runtime_context.render_dirty.clone(),
            )
        } else if runtime_context.restore_processes {
            if let Some(argv) = saved_launch_argv.as_ref().filter(|argv| !argv.is_empty()) {
                match TerminalRuntime::spawn_with_initial_history(
                    *id,
                    rows,
                    cols,
                    cwd.clone(),
                    runtime_context.scrollback_limit_bytes,
                    crate::terminal_theme::TerminalTheme::default(),
                    runtime_context.shell_config,
                    startup.initial_history_ansi,
                    runtime_context.events.clone(),
                    runtime_context.render_notify.clone(),
                    runtime_context.render_dirty.clone(),
                ) {
                    Ok(runtime) => {
                        let command = restored_process_shell_command(argv);
                        match runtime.try_send_bytes(Bytes::from(format!("{command}\n"))) {
                            Ok(()) => Ok(runtime),
                            Err(err) => {
                                warn!(
                                    tab = ?snap.custom_name,
                                    pane_id = id.raw(),
                                    err = ?err,
                                    "failed to send restored pane process command, falling back to shell"
                                );
                                runtime.shutdown();
                                TerminalRuntime::spawn_with_initial_history(
                                    *id,
                                    rows,
                                    cols,
                                    cwd.clone(),
                                    runtime_context.scrollback_limit_bytes,
                                    crate::terminal_theme::TerminalTheme::default(),
                                    runtime_context.shell_config,
                                    startup.initial_history_ansi,
                                    runtime_context.events.clone(),
                                    runtime_context.render_notify.clone(),
                                    runtime_context.render_dirty.clone(),
                                )
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            tab = ?snap.custom_name,
                            pane_id = id.raw(),
                            err = %err,
                            "failed to restore saved pane process, falling back to shell"
                        );
                        TerminalRuntime::spawn_with_initial_history(
                            *id,
                            rows,
                            cols,
                            cwd.clone(),
                            runtime_context.scrollback_limit_bytes,
                            crate::terminal_theme::TerminalTheme::default(),
                            runtime_context.shell_config,
                            startup.initial_history_ansi,
                            runtime_context.events.clone(),
                            runtime_context.render_notify.clone(),
                            runtime_context.render_dirty.clone(),
                        )
                    }
                }
            } else {
                TerminalRuntime::spawn_with_initial_history(
                    *id,
                    rows,
                    cols,
                    cwd.clone(),
                    runtime_context.scrollback_limit_bytes,
                    crate::terminal_theme::TerminalTheme::default(),
                    runtime_context.shell_config,
                    startup.initial_history_ansi,
                    runtime_context.events.clone(),
                    runtime_context.render_notify.clone(),
                    runtime_context.render_dirty.clone(),
                )
            }
        } else {
            TerminalRuntime::spawn_with_initial_history(
                *id,
                rows,
                cols,
                cwd.clone(),
                runtime_context.scrollback_limit_bytes,
                crate::terminal_theme::TerminalTheme::default(),
                runtime_context.shell_config,
                startup.initial_history_ansi,
                runtime_context.events.clone(),
                runtime_context.render_notify.clone(),
                runtime_context.render_dirty.clone(),
            )
        };

        match runtime_result {
            Ok(runtime) => {
                let terminal_id = TerminalId::alloc();
                let mut terminal = TerminalState::new(terminal_id.clone(), cwd.clone());
                if let Some(argv) = was_imported.then(|| saved_launch_argv.clone()).flatten() {
                    terminal = terminal.with_launch_argv(argv).with_respawn_shell_on_exit();
                }
                if let Some(label) = saved_label {
                    terminal.set_manual_label(label);
                }
                panes.insert(*id, PaneState::new(terminal_id.clone()));
                terminal_runtimes.insert(terminal_id, runtime);
                terminals.push(terminal);
            }
            Err(e) => {
                if was_imported {
                    failed_imports += 1;
                    error!(
                        tab = ?snap.custom_name,
                        pane_id = id.raw(),
                        err = %e,
                        "failed to restore imported pane"
                    );
                }
                error!(
                    tab = ?snap.custom_name,
                    pane_id = id.raw(),
                    err = %e,
                    "failed to restore pane, skipping"
                );
            }
        }
    }

    if panes.is_empty() {
        warn!(
            tab = ?snap.custom_name,
            "no panes could be restored for tab, dropping it"
        );
        return (None, failed_imports);
    }

    let surviving: HashSet<PaneId> = panes.keys().copied().collect();
    let Some(node) = prune_restored_node(node, &surviving) else {
        warn!(
            tab = ?snap.custom_name,
            "restored tab lost all panes after pruning missing layout nodes"
        );
        return (None, failed_imports);
    };
    let pane_ids = collect_pane_ids(&node);
    let Some(focus) = resolve_restored_pane(snap.focused, &id_map, &surviving, &pane_ids) else {
        return (None, failed_imports);
    };
    let Some(root_pane) = resolve_restored_pane(snap.root_pane, &id_map, &surviving, &pane_ids)
    else {
        return (None, failed_imports);
    };
    let layout = TileLayout::from_saved(node, focus);
    let pane_numbers = pane_ids
        .iter()
        .filter_map(|id| {
            let saved = snap.panes.get(reverse_id_map.get(id)?)?;
            Some((*id, saved.public_number?))
        })
        .collect();

    (
        Some((
            crate::workspace::Tab {
                custom_name: snap.custom_name.clone(),
                number,
                root_pane,
                layout,
                panes,
                popup_panes: HashMap::new(),
                focused_popup: None,
                #[cfg(test)]
                runtimes: HashMap::new(),
                zoomed: snap.zoomed,
                synchronized: false,
                last_focused: 0,
                events: runtime_context.events.clone(),
                render_notify: runtime_context.render_notify.clone(),
                render_dirty: runtime_context.render_dirty.clone(),
            },
            pane_numbers,
            terminals,
            terminal_runtimes,
        )),
        failed_imports,
    )
}

fn pane_restore_startup(history: Option<&PaneHistorySnapshot>) -> PaneRestoreStartup<'_> {
    PaneRestoreStartup {
        initial_history_ansi: history.map(|history| history.ansi.as_str()),
    }
}

fn restored_process_shell_command(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| shell_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote_arg(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '@' | '%' | '_' | '+' | '=' | ':' | ',' | '.' | '/' | '-'
                )
        })
    {
        return value.to_string();
    }

    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(super) fn prune_restored_node(node: Node, surviving: &HashSet<PaneId>) -> Option<Node> {
    match node {
        Node::Pane(id) => surviving.contains(&id).then_some(Node::Pane(id)),
        Node::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let first = prune_restored_node(*first, surviving);
            let second = prune_restored_node(*second, surviving);
            match (first, second) {
                (Some(first), Some(second)) => Some(Node::Split {
                    direction,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(remaining), None) | (None, Some(remaining)) => Some(remaining),
                (None, None) => None,
            }
        }
    }
}

pub(super) fn resolve_restored_pane(
    saved_old_id: Option<u32>,
    id_map: &HashMap<u32, PaneId>,
    surviving: &HashSet<PaneId>,
    pane_ids: &[PaneId],
) -> Option<PaneId> {
    saved_old_id
        .and_then(|old_id| id_map.get(&old_id).copied())
        .filter(|pane_id| surviving.contains(pane_id))
        .or_else(|| pane_ids.first().copied())
}

/// Restore a layout tree, remapping every pane ID to a fresh globally unique one.
/// Returns the new tree and a map of old_raw_id → new PaneId.
pub(super) fn restore_node_remapped(snap: &LayoutSnapshot) -> (Node, HashMap<u32, PaneId>) {
    let mut id_map = HashMap::new();
    let node = remap_inner(snap, &mut id_map);
    (node, id_map)
}

fn remap_inner(snap: &LayoutSnapshot, id_map: &mut HashMap<u32, PaneId>) -> Node {
    match snap {
        LayoutSnapshot::Pane(old_id) => {
            let new_id = PaneId::alloc();
            id_map.insert(*old_id, new_id);
            Node::Pane(new_id)
        }
        LayoutSnapshot::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let first_node = remap_inner(first, id_map);
            let second_node = remap_inner(second, id_map);
            let dir = match direction {
                DirectionSnapshot::Horizontal => Direction::Horizontal,
                DirectionSnapshot::Vertical => Direction::Vertical,
            };
            Node::Split {
                direction: dir,
                ratio: *ratio,
                first: Box::new(first_node),
                second: Box::new(second_node),
            }
        }
    }
}

pub(super) fn collect_pane_ids(node: &Node) -> Vec<PaneId> {
    let mut ids = Vec::new();
    collect_ids_inner(node, &mut ids);
    ids
}

fn collect_ids_inner(node: &Node, ids: &mut Vec<PaneId>) {
    match node {
        Node::Pane(id) => ids.push(*id),
        Node::Split { first, second, .. } => {
            collect_ids_inner(first, ids);
            collect_ids_inner(second, ids);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_and_restore_node_round_trip() {
        let node = Node::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(Node::Pane(PaneId::from_raw(0))),
            second: Box::new(Node::Split {
                direction: Direction::Vertical,
                ratio: 0.3,
                first: Box::new(Node::Pane(PaneId::from_raw(1))),
                second: Box::new(Node::Pane(PaneId::from_raw(2))),
            }),
        };

        let snap = super::super::snapshot::capture_node(&node);
        let (restored, id_map) = restore_node_remapped(&snap);

        assert_eq!(id_map.len(), 3);
        let ids = collect_pane_ids(&restored);
        assert_eq!(ids.len(), 3);
        let unique: std::collections::HashSet<u32> = ids.iter().map(|id| id.raw()).collect();
        assert_eq!(unique.len(), 3);
    }

    #[test]
    fn prune_restored_node_collapses_missing_branch() {
        let keep = PaneId::from_raw(11);
        let missing = PaneId::from_raw(12);
        let node = Node::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(Node::Pane(keep)),
            second: Box::new(Node::Pane(missing)),
        };
        let surviving = std::collections::HashSet::from([keep]);

        let pruned = prune_restored_node(node, &surviving).expect("remaining pane should survive");

        assert!(matches!(pruned, Node::Pane(id) if id == keep));
    }

    #[test]
    fn resolve_restored_pane_prefers_surviving_saved_id_and_falls_back_to_first_remaining() {
        let first = PaneId::from_raw(21);
        let second = PaneId::from_raw(22);
        let id_map = HashMap::from([(0_u32, first), (1_u32, second)]);
        let surviving = std::collections::HashSet::from([first]);
        let pane_ids = vec![first];

        assert_eq!(
            resolve_restored_pane(Some(0), &id_map, &surviving, &pane_ids),
            Some(first)
        );
        assert_eq!(
            resolve_restored_pane(Some(1), &id_map, &surviving, &pane_ids),
            Some(first)
        );
    }

    #[test]
    fn pane_restore_startup_keeps_history() {
        let history = super::super::snapshot::PaneHistorySnapshot {
            ansi: "RESTORED_HISTORY\r\n".into(),
            lines: 1,
        };

        let startup = pane_restore_startup(Some(&history));

        assert_eq!(startup.initial_history_ansi, Some("RESTORED_HISTORY\r\n"));
    }

    #[test]
    fn restored_process_shell_command_quotes_argv() {
        let argv = vec![
            "nvim".to_string(),
            "two words".to_string(),
            "can't".to_string(),
            "".to_string(),
            "$HOME".to_string(),
        ];

        assert_eq!(
            restored_process_shell_command(&argv),
            "nvim 'two words' 'can'\\''t' '' '$HOME'"
        );
    }

    #[test]
    fn restored_panes_keep_their_public_numbers() {
        let [a, b, c, d] = [1, 2, 3, 4].map(PaneId::from_raw);
        let numbers = |saved: &[(PaneId, usize)], next| {
            let saved = saved.iter().copied().collect();
            let (numbers, next) =
                restore_public_pane_numbers([a, b, c, d].into_iter(), &saved, next);
            ([a, b, c, d].map(|id| numbers[&id]), next)
        };

        assert_eq!(
            numbers(&[(a, 7), (b, 2), (c, 5), (d, 1)], Some(12)),
            ([7, 2, 5, 1], 12)
        );
        // Written by a version that did not save numbers.
        assert_eq!(numbers(&[], None), ([1, 2, 3, 4], 5));
        // Damaged: repeated, zero and out of range numbers, stale counter.
        assert_eq!(
            numbers(&[(a, 7), (b, 7), (c, 0), (d, usize::MAX)], Some(3)),
            ([7, 8, 9, 10], 11)
        );
    }

    #[tokio::test]
    async fn restore_applies_saved_public_pane_numbers() {
        let (mut snapshot, _) = snapshot_with_saved_pane_history();
        snapshot.tabs[0].panes.get_mut(&0).unwrap().public_number = Some(6);
        snapshot.next_public_pane_number = Some(9);
        let (events, _events_rx) = mpsc::channel(8);

        let (session, _terminals, runtimes) = restore(
            &snapshot,
            None,
            test_restore_options(false),
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::default()),
        );

        let session = session.expect("restored session");
        let pane_id = session.tabs[0].root_pane;
        assert_eq!(session.public_pane_number(pane_id), Some(6));
        assert_eq!(session.next_public_pane_number, 9);
        for runtime in runtimes.into_values() {
            runtime.shutdown();
        }
    }

    #[tokio::test]
    async fn restore_seeds_saved_pane_history_into_runtime() {
        let (snapshot, history) = snapshot_with_saved_pane_history();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::<RenderSignal>::default();

        let (_workspaces, _terminals, runtimes) = restore(
            &snapshot,
            Some(&history),
            test_restore_options(true),
            events,
            render_notify,
            render_dirty,
        );
        let runtime = runtimes
            .values()
            .next()
            .expect("restored runtime should exist");

        assert!(
            runtime
                .recent_unwrapped_text(10)
                .contains("RESTORED_HISTORY"),
            "saved history should be visible in the restored terminal backend"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.cwd().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = runtime.try_send_bytes(bytes::Bytes::from_static(b"exit\n"));
    }

    #[tokio::test]
    async fn restore_without_history_snapshot_keeps_pane_contents_empty() {
        let (snapshot, _history) = snapshot_with_saved_pane_history();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::<RenderSignal>::default();

        let (_workspaces, _terminals, runtimes) = restore(
            &snapshot,
            None,
            test_restore_options(true),
            events,
            render_notify,
            render_dirty,
        );
        let runtime = runtimes
            .values()
            .next()
            .expect("restored runtime should exist");

        assert!(
            !runtime
                .recent_unwrapped_text(10)
                .contains("RESTORED_HISTORY"),
            "pane history should not restore unless a history snapshot is supplied"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.cwd().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = runtime.try_send_bytes(bytes::Bytes::from_static(b"exit\n"));
    }

    #[tokio::test]
    async fn restore_runs_saved_argv_through_shell_when_enabled() {
        let (mut snapshot, _history) = snapshot_with_saved_pane_history();
        let argv = vec!["printf".to_string(), "GMUX_RESTORED_ARGV".to_string()];
        snapshot.tabs[0].panes.get_mut(&0).unwrap().launch_argv = Some(argv.clone());
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::<RenderSignal>::default();

        let (_workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            test_restore_options(true),
            events,
            render_notify,
            render_dirty,
        );

        let terminal = terminals.values().next().expect("restored terminal");
        assert_eq!(terminal.launch_argv, None);
        assert!(!terminal.respawn_shell_on_exit);

        let runtime = runtimes.values().next().expect("restored runtime");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !runtime
            .recent_unwrapped_text(10)
            .contains("GMUX_RESTORED_ARGV")
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            runtime
                .recent_unwrapped_text(10)
                .contains("GMUX_RESTORED_ARGV"),
            "saved argv should be sent to the restored shell"
        );
        let _ = runtime.try_send_bytes(bytes::Bytes::from_static(b"exit\n"));
    }

    #[tokio::test]
    async fn restore_ignores_saved_argv_when_disabled() {
        let (mut snapshot, _history) = snapshot_with_saved_pane_history();
        snapshot.tabs[0].panes.get_mut(&0).unwrap().launch_argv = Some(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "sleep 5".to_string(),
        ]);
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::<RenderSignal>::default();

        let (_workspaces, terminals, _runtimes) = restore(
            &snapshot,
            None,
            test_restore_options(false),
            events,
            render_notify,
            render_dirty,
        );

        let terminal = terminals.values().next().expect("restored terminal");
        assert_eq!(terminal.launch_argv, None);
        assert!(!terminal.respawn_shell_on_exit);
    }

    #[tokio::test]
    async fn restore_keeps_shell_when_saved_argv_command_is_missing() {
        let (mut snapshot, _history) = snapshot_with_saved_pane_history();
        snapshot.tabs[0].panes.get_mut(&0).unwrap().launch_argv =
            Some(vec!["/definitely/not/a/gmux-test-command".to_string()]);
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::<RenderSignal>::default();

        let (_workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            test_restore_options(true),
            events,
            render_notify,
            render_dirty,
        );

        assert_eq!(runtimes.len(), 1);
        let terminal = terminals.values().next().expect("restored terminal");
        assert_eq!(terminal.launch_argv, None);
        assert!(!terminal.respawn_shell_on_exit);

        let runtime = runtimes.values().next().expect("restored runtime");
        let _ = runtime.try_send_bytes(bytes::Bytes::from_static(b"exit\n"));
    }

    fn test_restore_options(restore_processes: bool) -> RestoreOptions<'static> {
        RestoreOptions {
            rows: 5,
            cols: 40,
            scrollback_limit_bytes: 4096,
            default_shell: "/bin/sh",
            shell_mode: crate::config::ShellModeConfig::NonLogin,
            pane_term: crate::config::DEFAULT_TERMINAL_TERM,
            restore_processes,
        }
    }

    fn snapshot_with_saved_pane_history() -> (SessionSnapshot, SessionHistorySnapshot) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let mut panes = HashMap::new();
        panes.insert(
            0,
            super::super::snapshot::PaneSnapshot {
                cwd: cwd.clone(),
                label: None,
                launch_argv: None,
                public_number: None,
            },
        );
        let history = SessionHistorySnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            tabs: vec![super::super::snapshot::TabHistorySnapshot {
                panes: HashMap::from([(
                    0,
                    super::super::snapshot::PaneHistorySnapshot {
                        ansi: "RESTORED_HISTORY\r\n".to_string(),
                        lines: 1,
                    },
                )]),
            }],
        };
        let tabs = vec![TabSnapshot {
            custom_name: None,
            layout: LayoutSnapshot::Pane(0),
            panes,
            zoomed: false,
            focused: Some(0),
            root_pane: Some(0),
        }];
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            tabs: tabs.clone(),
            active_tab: 0,
            next_public_pane_number: None,
        };
        (snapshot, history)
    }
}
