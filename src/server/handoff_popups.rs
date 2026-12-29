//! Popup panes in a live handoff.
//!
//! A saved session leaves popups out, because their command cannot be started
//! again. A handoff keeps the command running, so it carries them separately.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::handoff_runtime::ImportedHandoffRuntime;
use crate::layout::PaneId;
use crate::pane::PaneState;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};
use crate::workspace::{PopupGeometry, PopupPaneState};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PopupHandoff {
    pane_id: u32,
    tab_index: usize,
    geometry: PopupGeometry,
    /// Missing when that pane is gone.
    previous_focus: Option<u32>,
    focused: bool,
    public_number: Option<usize>,
    cwd: PathBuf,
    label: Option<String>,
    launch_argv: Option<Vec<String>>,
}

/// Popups of the only session.
pub(crate) fn capture(app: &App) -> Vec<PopupHandoff> {
    let Some(session) = app.state.session() else {
        return Vec::new();
    };
    let mut popups = Vec::new();
    for (tab_index, tab) in session.tabs.iter().enumerate() {
        for (pane_id, popup) in &tab.popup_panes {
            let terminal = tab
                .terminal_id(*pane_id)
                .and_then(|terminal_id| app.state.terminals.get(terminal_id));
            popups.push(PopupHandoff {
                pane_id: pane_id.raw(),
                tab_index,
                geometry: popup.geometry,
                previous_focus: tab
                    .panes
                    .contains_key(&popup.previous_focus)
                    .then(|| popup.previous_focus.raw()),
                focused: tab.focused_popup == Some(*pane_id),
                public_number: session.public_pane_number(*pane_id),
                cwd: tab
                    .cwd_for_pane(*pane_id, &app.state.terminals, &app.terminal_runtimes)
                    .unwrap_or_else(|| "/".into()),
                label: terminal.and_then(|terminal| terminal.manual_label.clone()),
                launch_argv: terminal.and_then(|terminal| terminal.launch_argv.clone()),
            });
        }
    }
    popups.sort_by_key(|popup| popup.pane_id);
    popups
}

/// Takes the popups out of the imported panes. What is left has to be part of
/// the saved layout.
pub(crate) fn take_imports(
    popups: Vec<PopupHandoff>,
    imports: &mut HashMap<u32, ImportedHandoffRuntime>,
) -> Vec<(PopupHandoff, ImportedHandoffRuntime)> {
    popups
        .into_iter()
        .filter_map(|popup| {
            let import = imports.remove(&popup.pane_id)?;
            Some((popup, import))
        })
        .collect()
}

/// Puts the popups back over the tabs of the restored session.
pub(crate) fn restore(
    app: &mut App,
    popups: Vec<(PopupHandoff, ImportedHandoffRuntime)>,
    scrollback_limit_bytes: usize,
) -> io::Result<()> {
    let missing = || io::Error::other("a handed off popup belongs to no restored tab");
    // A popup can have opened over another one.
    let popups: Vec<_> = popups
        .into_iter()
        .map(|(popup, import)| (PaneId::alloc(), popup, import))
        .collect();
    for (pane_id, popup, _) in &popups {
        if pane_id.raw() != popup.pane_id {
            app.state.pane_id_aliases.insert(popup.pane_id, *pane_id);
        }
    }
    for (pane_id, popup, import) in popups {
        let runtime = TerminalRuntime::from_handoff_fd(
            ImportedHandoffRuntime {
                master_fd: import.master_fd,
                state: import.state.with_pane_id(pane_id),
                screens: import.screens,
            },
            scrollback_limit_bytes,
            crate::terminal_theme::TerminalTheme::default(),
            app.event_tx.clone(),
            app.render_notify.clone(),
            app.render_dirty.clone(),
        )?;
        let terminal_id = TerminalId::alloc();
        let mut terminal = TerminalState::new(terminal_id.clone(), popup.cwd);
        if let Some(argv) = popup.launch_argv {
            terminal = terminal.with_launch_argv(argv);
        }
        if let Some(label) = popup.label {
            terminal.set_manual_label(label);
        }
        let previous_focus = popup.previous_focus.map(|raw| {
            let restored = app.state.pane_id_aliases.get(&raw).copied();
            restored.unwrap_or_else(|| PaneId::from_raw(raw))
        });
        let session = app.state.session_mut().ok_or_else(missing)?;
        let tab = session.tabs.get_mut(popup.tab_index).ok_or_else(missing)?;
        tab.panes
            .insert(pane_id, PaneState::new(terminal_id.clone()));
        tab.popup_panes.insert(
            pane_id,
            PopupPaneState {
                geometry: popup.geometry,
                previous_focus: previous_focus.unwrap_or_else(|| tab.layout.focused()),
            },
        );
        if popup.focused {
            tab.focused_popup = Some(pane_id);
        }
        session.adopt_public_pane_number(pane_id, popup.public_number);
        app.state.terminals.insert(terminal_id.clone(), terminal);
        app.terminal_runtimes.insert(terminal_id, runtime);
    }
    Ok(())
}
