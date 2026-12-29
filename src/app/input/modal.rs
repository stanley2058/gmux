use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Direction, Rect};

use crate::{
    app::state::{AppState, ContextMenuKind, ContextMenuState, MenuListState, Mode},
    input::TerminalKey,
    layout::NavDirection,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModalAction {
    Continue,
    Save,
    Clear,
    Cancel,
    Confirm,
    Apply,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModalKeyBinding {
    Enter,
    Esc,
    CtrlC,
}

impl ModalKeyBinding {
    fn matches(self, key: &KeyEvent) -> bool {
        match self {
            Self::Enter => key.code == KeyCode::Enter,
            Self::Esc => key.code == KeyCode::Esc,
            Self::CtrlC => {
                key.code == KeyCode::Char('c')
                    && key.modifiers == crossterm::event::KeyModifiers::CONTROL
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ModalActionSpec<A> {
    pub action: A,
    pub bindings: &'static [ModalKeyBinding],
}

pub(super) fn modal_action_from_key<A: Copy>(
    key: &KeyEvent,
    specs: &[ModalActionSpec<A>],
) -> Option<A> {
    specs
        .iter()
        .find(|spec| spec.bindings.iter().any(|binding| binding.matches(key)))
        .map(|spec| spec.action)
}

pub(super) fn modal_action_from_buttons<A: Copy>(
    col: u16,
    row: u16,
    buttons: &[(Rect, A)],
) -> Option<A> {
    buttons.iter().find_map(|(rect, action)| {
        (col >= rect.x && col < rect.x + rect.width && row >= rect.y && row < rect.y + rect.height)
            .then_some(*action)
    })
}

pub(super) fn is_plain_quit_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('q') && key.modifiers.is_empty()
}

pub(super) fn is_prev_list_key(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Up | KeyCode::Char('k'))
        || (key.code == KeyCode::Char('p') && key.modifiers == KeyModifiers::CONTROL)
}

pub(super) fn is_next_list_key(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Down | KeyCode::Char('j'))
        || (key.code == KeyCode::Char('n') && key.modifiers == KeyModifiers::CONTROL)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobalMenuAction {
    Detach,
    Keybinds,
    ReloadConfig,
    Settings,
    Update,
}

impl GlobalMenuAction {
    pub(crate) fn label(self, state: &AppState) -> String {
        match self {
            Self::Detach => "detach".to_string(),
            Self::Keybinds => "keybinds".to_string(),
            Self::ReloadConfig => "reload config".to_string(),
            Self::Settings => "settings".to_string(),
            Self::Update => state
                .update
                .available
                .as_ref()
                .map(|release| format!("update to {}", release.version))
                .unwrap_or_else(|| "update".to_string()),
        }
    }
}

pub(super) fn global_menu_actions(state: &AppState) -> Vec<GlobalMenuAction> {
    let mut actions = Vec::new();
    if state.update.available.is_some() {
        actions.push(GlobalMenuAction::Update);
    }
    actions.extend([
        GlobalMenuAction::Settings,
        GlobalMenuAction::Keybinds,
        GlobalMenuAction::ReloadConfig,
    ]);
    actions.push(GlobalMenuAction::Detach);
    actions
}

pub(super) fn open_global_menu(state: &mut AppState) {
    state.global_menu = MenuListState::new(0);
    state.mode = Mode::GlobalMenu;
}

pub(super) fn open_keybind_help(state: &mut AppState) {
    state.keybind_help.scroll = 0;
    state.mode = Mode::KeybindHelp;
}

pub(super) fn request_detach(state: &mut AppState) {
    if state.detach_exits {
        state.should_quit = true;
    } else {
        state.detach_requested = true;
    }
}

pub(super) fn apply_global_menu_action(state: &mut AppState, action: GlobalMenuAction) {
    match action {
        GlobalMenuAction::Detach => {
            leave_modal(state);
            request_detach(state);
        }
        GlobalMenuAction::Keybinds => open_keybind_help(state),
        GlobalMenuAction::ReloadConfig => {
            state.request_reload_config = true;
            leave_modal(state);
        }
        GlobalMenuAction::Settings => super::settings::open_settings(state),
        GlobalMenuAction::Update => {
            if state.update.installing {
                state.update.message = Some("update already in progress".to_string());
                state.mode = Mode::UpdateMessage;
            } else if !crate::update::self_update_enabled() {
                state.update.message =
                    Some("self-update is disabled by package distributor".to_string());
                state.mode = Mode::UpdateMessage;
            } else {
                state.mode = Mode::UpdateConfirm;
            }
        }
    }
}

pub(crate) fn handle_global_menu_key(state: &mut AppState, key: KeyEvent) {
    let actions = global_menu_actions(state);
    if is_plain_quit_key(&key) {
        leave_modal(state);
        return;
    }
    if is_prev_list_key(&key) {
        state.global_menu.move_prev();
        return;
    }
    if is_next_list_key(&key) {
        state.global_menu.move_next(actions.len());
        return;
    }
    match key.code {
        KeyCode::Esc => leave_modal(state),
        KeyCode::Enter => {
            if let Some(action) = actions.get(state.global_menu.highlighted).copied() {
                apply_global_menu_action(state, action);
            }
        }
        _ => {}
    }
}

pub(crate) fn handle_navigator_key(
    state: &mut AppState,
    terminal_runtimes: &crate::terminal::TerminalRuntimeRegistry,
    key: KeyEvent,
) {
    if state.navigator.search_focused {
        match key.code {
            KeyCode::Esc => {
                if state.navigator.query.is_empty() {
                    leave_modal(state);
                } else {
                    state.navigator.query.clear();
                    state.clamp_navigator_selection_from(terminal_runtimes);
                }
            }
            KeyCode::Enter => {
                state.accept_navigator_selection_from(terminal_runtimes);
            }
            KeyCode::Backspace => {
                state.navigator.query.pop();
                state.clamp_navigator_selection_from(terminal_runtimes);
            }
            KeyCode::Up => state.move_navigator_selection_from(terminal_runtimes, -1),
            KeyCode::Down => state.move_navigator_selection_from(terminal_runtimes, 1),
            KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => {
                state.move_navigator_selection_from(terminal_runtimes, 1)
            }
            KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
                state.move_navigator_selection_from(terminal_runtimes, -1)
            }
            KeyCode::Home => {
                state.navigator.selected = 0;
                state.ensure_navigator_selection_visible_from(terminal_runtimes);
            }
            KeyCode::End => {
                state.navigator.selected = state
                    .navigator_rows_from(terminal_runtimes)
                    .len()
                    .saturating_sub(1);
                state.ensure_navigator_selection_visible_from(terminal_runtimes);
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                state.navigator.query.clear();
                state.clamp_navigator_selection_from(terminal_runtimes);
            }
            KeyCode::Char(c)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                state.navigator.query.push(c);
                state.clamp_navigator_selection_from(terminal_runtimes);
            }
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Esc => {
            if state.navigator.query.is_empty() {
                leave_modal(state);
            } else {
                state.navigator.query.clear();
                state.clamp_navigator_selection_from(terminal_runtimes);
            }
        }
        KeyCode::Enter => {
            state.accept_navigator_selection_from(terminal_runtimes);
        }
        KeyCode::Char('/') => {
            state.navigator.query.clear();
            state.navigator.search_focused = true;
            state.clamp_navigator_selection_from(terminal_runtimes);
        }
        KeyCode::Down => state.move_navigator_selection_from(terminal_runtimes, 1),
        KeyCode::Up => state.move_navigator_selection_from(terminal_runtimes, -1),
        KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => {
            state.move_navigator_selection_from(terminal_runtimes, 1)
        }
        KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            state.move_navigator_selection_from(terminal_runtimes, -1)
        }
        KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => state
            .move_navigator_selection_from(
                terminal_runtimes,
                (state.navigator_body_rect().height / 2).max(1) as isize,
            ),
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => state
            .move_navigator_selection_from(
                terminal_runtimes,
                -((state.navigator_body_rect().height / 2).max(1) as isize),
            ),
        KeyCode::Home => {
            state.navigator.selected = 0;
            state.ensure_navigator_selection_visible_from(terminal_runtimes);
        }
        KeyCode::End => {
            state.navigator.selected = state
                .navigator_rows_from(terminal_runtimes)
                .len()
                .saturating_sub(1);
            state.ensure_navigator_selection_visible_from(terminal_runtimes);
        }
        _ => {}
    }
}

pub(crate) fn handle_keybind_help_key(state: &mut AppState, key: KeyEvent) {
    if is_plain_quit_key(&key) {
        leave_modal(state);
        return;
    }
    if is_prev_list_key(&key) {
        state.scroll_keybind_help(-1);
        return;
    }
    if is_next_list_key(&key) {
        state.scroll_keybind_help(1);
        return;
    }
    match key.code {
        KeyCode::PageUp => state.scroll_keybind_help(-8),
        KeyCode::PageDown => state.scroll_keybind_help(8),
        KeyCode::Home => state.keybind_help.scroll = 0,
        KeyCode::End => state.keybind_help.scroll = state.keybind_help_max_scroll(),
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?') => leave_modal(state),
        _ => {}
    }
}

pub(crate) fn handle_update_confirm_key(state: &mut AppState, key: KeyEvent) {
    if state.update.installing {
        return;
    }

    match key.code {
        KeyCode::Enter => {
            state.request_start_self_update = true;
            state.update.installing = true;
            state.update.message = Some("updating gmux".to_string());
        }
        KeyCode::Esc => leave_modal(state),
        _ if is_plain_quit_key(&key) => leave_modal(state),
        _ => {}
    }
}

pub(crate) fn handle_update_message_key(state: &mut AppState, key: KeyEvent) {
    match key.code {
        KeyCode::Enter | KeyCode::Esc => {
            state.update.message = None;
            leave_modal(state);
        }
        _ if is_plain_quit_key(&key) => {
            state.update.message = None;
            leave_modal(state);
        }
        _ => {}
    }
}

pub(super) fn open_rename_active_tab(state: &mut AppState, replace_on_type: bool) {
    state.collapse_to_single_session();
    state.creating_new_tab = false;
    state.requested_new_tab_name = None;
    state.rename_pane_target = None;
    if let Some(ws) = state.session() {
        if let Some(name) = ws.active_tab_display_name() {
            state.name_input = name;
            state.name_input_replace_on_type = replace_on_type;
            state.mode = Mode::RenameTab;
        }
    }
}

pub(super) fn open_rename_pane(state: &mut AppState, pane_id: crate::layout::PaneId) {
    state.collapse_to_single_session();
    let Some(ws) = state.session() else {
        return;
    };
    let Some(pane) = ws.pane_state(pane_id) else {
        return;
    };
    let terminal = state.terminals.get(&pane.attached_terminal_id);
    state.creating_new_tab = false;
    state.requested_new_tab_name = None;
    state.rename_pane_target = Some(pane_id);
    state.name_input = terminal
        .and_then(|t| t.manual_label.clone())
        .unwrap_or_default();
    state.name_input_replace_on_type = terminal.and_then(|t| t.manual_label.as_ref()).is_none();
    state.mode = Mode::RenamePane;
}

fn next_new_tab_default_name(state: &AppState) -> String {
    state
        .session()
        .map(|ws| (ws.tabs.len() + 1).to_string())
        .unwrap_or_else(|| "1".to_string())
}

pub(super) fn open_new_tab_dialog(state: &mut AppState) {
    state.creating_new_tab = true;
    state.requested_new_tab_name = None;
    state.rename_pane_target = None;
    state.name_input = next_new_tab_default_name(state);
    state.name_input_replace_on_type = true;
    state.mode = Mode::RenameTab;
}

pub(super) fn leave_modal(state: &mut AppState) {
    if state.session().is_some() {
        state.mode = Mode::Terminal;
    } else {
        state.mode = Mode::Navigate;
    }
}

pub(super) const ONBOARDING_WELCOME_ACTIONS: &[ModalActionSpec<ModalAction>] = &[ModalActionSpec {
    action: ModalAction::Continue,
    bindings: &[ModalKeyBinding::Enter],
}];

pub(super) const RENAME_ACTIONS: &[ModalActionSpec<ModalAction>] = &[
    ModalActionSpec {
        action: ModalAction::Save,
        bindings: &[ModalKeyBinding::Enter],
    },
    ModalActionSpec {
        action: ModalAction::Clear,
        bindings: &[ModalKeyBinding::CtrlC],
    },
    ModalActionSpec {
        action: ModalAction::Cancel,
        bindings: &[ModalKeyBinding::Esc],
    },
];

pub(super) const CONFIRM_CLOSE_ACTIONS: &[ModalActionSpec<ModalAction>] = &[
    ModalActionSpec {
        action: ModalAction::Confirm,
        bindings: &[ModalKeyBinding::Enter],
    },
    ModalActionSpec {
        action: ModalAction::Cancel,
        bindings: &[ModalKeyBinding::Esc],
    },
];

pub(super) const SETTINGS_ACTIONS: &[ModalActionSpec<ModalAction>] = &[
    ModalActionSpec {
        action: ModalAction::Apply,
        bindings: &[ModalKeyBinding::Enter],
    },
    ModalActionSpec {
        action: ModalAction::Close,
        bindings: &[ModalKeyBinding::Esc],
    },
];

pub(super) fn apply_rename_action(state: &mut AppState, action: ModalAction) {
    match action {
        ModalAction::Save => {
            let new_name = if state.name_input.trim().is_empty() {
                state.name_input.clone()
            } else {
                state.name_input.trim().to_string()
            };
            match state.mode {
                Mode::RenameTab if state.creating_new_tab => {
                    state.request_new_tab = true;
                    let default_name = next_new_tab_default_name(state);
                    state.requested_new_tab_name =
                        if new_name.is_empty() || new_name == default_name {
                            None
                        } else {
                            Some(new_name)
                        };
                }
                Mode::RenameTab => {
                    state.collapse_to_single_session();
                    if let Some(ws) = state.session_mut() {
                        let session_id = ws.id.clone();
                        let active_tab = ws.active_tab;
                        if let Some(tab) = ws.active_tab_mut() {
                            let keep_auto_name =
                                tab.is_auto_named() && new_name == tab.number.to_string();
                            if !new_name.is_empty() && !keep_auto_name {
                                tab.set_custom_name(new_name);
                                let tab_id = format!("{}:{}", session_id, active_tab + 1);
                                crate::logging::tab_renamed(&session_id, &tab_id);
                                state.mark_session_dirty();
                            }
                        }
                    }
                }
                Mode::RenamePane => {
                    state.collapse_to_single_session();
                    if let Some(pane_id) = state.rename_pane_target {
                        if let Some(ws) = state.session() {
                            if let Some(terminal_id) = ws
                                .pane_state(pane_id)
                                .map(|pane| pane.attached_terminal_id.clone())
                            {
                                if let Some(terminal) = state.terminals.get_mut(&terminal_id) {
                                    terminal.set_manual_label(new_name);
                                    state.mark_session_dirty();
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            state.creating_new_tab = false;
            state.rename_pane_target = None;
            state.name_input.clear();
            state.name_input_replace_on_type = false;
            leave_modal(state);
        }
        ModalAction::Clear => {
            state.name_input.clear();
            state.name_input_replace_on_type = false;
        }
        ModalAction::Cancel => {
            state.creating_new_tab = false;
            state.requested_new_tab_name = None;
            state.rename_pane_target = None;
            state.name_input.clear();
            state.name_input_replace_on_type = false;
            leave_modal(state);
        }
        _ => {}
    }
}

fn clear_rename_input(state: &mut AppState) {
    state.name_input.clear();
    state.name_input_replace_on_type = false;
}

fn delete_rename_input_char(state: &mut AppState) {
    if state.name_input_replace_on_type {
        clear_rename_input(state);
    } else {
        state.name_input.pop();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameWordDeleteClass {
    Word,
    Separator,
}

fn rename_word_delete_class(ch: char) -> RenameWordDeleteClass {
    if ch.is_alphanumeric() || ch == '_' {
        RenameWordDeleteClass::Word
    } else {
        RenameWordDeleteClass::Separator
    }
}

fn delete_rename_input_word(state: &mut AppState) {
    if state.name_input_replace_on_type {
        clear_rename_input(state);
        return;
    }

    while state
        .name_input
        .chars()
        .last()
        .is_some_and(char::is_whitespace)
    {
        state.name_input.pop();
    }

    let Some(class) = state
        .name_input
        .chars()
        .last()
        .map(rename_word_delete_class)
    else {
        return;
    };

    while state
        .name_input
        .chars()
        .last()
        .is_some_and(|ch| !ch.is_whitespace() && rename_word_delete_class(ch) == class)
    {
        state.name_input.pop();
    }
}

pub(crate) fn handle_rename_key(state: &mut AppState, key: KeyEvent) {
    if let Some(action) = modal_action_from_key(&key, RENAME_ACTIONS) {
        apply_rename_action(state, action);
        return;
    }

    match key.code {
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            clear_rename_input(state);
        }
        KeyCode::Backspace if key.modifiers.contains(KeyModifiers::SUPER) => {
            clear_rename_input(state);
        }
        KeyCode::Backspace
            if key.modifiers.contains(KeyModifiers::CONTROL)
                || key.modifiers.contains(KeyModifiers::ALT) =>
        {
            delete_rename_input_word(state);
        }
        KeyCode::Char('h' | 'w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            delete_rename_input_word(state);
        }
        KeyCode::Backspace => delete_rename_input_char(state),
        KeyCode::Char(c) if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
            if state.name_input_replace_on_type {
                clear_rename_input(state);
            }
            state.name_input.push(c);
        }
        _ => {}
    }
}

pub(crate) fn handle_resize_key(state: &mut AppState, raw_key: TerminalKey) {
    let key = raw_key.as_key_event();
    if key.code == KeyCode::Esc
        || key.code == KeyCode::Enter
        || is_plain_quit_key(&key)
        || state.keybinds.resize_mode.matches_prefix_key(raw_key)
        || state.keybinds.resize_mode.matches_direct_key(raw_key)
    {
        leave_modal(state);
        return;
    }

    match key.code {
        KeyCode::Char('h') | KeyCode::Left => {
            state.resize_pane(NavDirection::Left);
        }
        KeyCode::Char('l') | KeyCode::Right => {
            state.resize_pane(NavDirection::Right);
        }
        KeyCode::Char('j') | KeyCode::Down => {
            state.resize_pane(NavDirection::Down);
        }
        KeyCode::Char('k') | KeyCode::Up => {
            state.resize_pane(NavDirection::Up);
        }
        _ => {}
    }
}

pub(super) fn confirm_close_accept(state: &mut AppState) {
    state.close_session();
    if !state.has_session() {
        state.mode = Mode::Navigate;
    } else {
        state.mode = Mode::Terminal;
    }
}

pub(super) fn confirm_close_cancel(state: &mut AppState) {
    state.mode = Mode::Navigate;
}

pub(crate) fn handle_confirm_close_key(state: &mut AppState, key: KeyEvent) {
    if is_plain_quit_key(&key) {
        confirm_close_cancel(state);
        return;
    }
    match modal_action_from_key(&key, CONFIRM_CLOSE_ACTIONS) {
        Some(ModalAction::Confirm) => confirm_close_accept(state),
        Some(ModalAction::Cancel) => confirm_close_cancel(state),
        _ => {}
    }
}

pub(super) fn apply_context_menu_action(
    state: &mut AppState,
    terminal_runtimes: &mut crate::terminal::TerminalRuntimeRegistry,
    menu: ContextMenuState,
    idx: usize,
) {
    let item = menu.items().get(idx).copied();
    match (menu.kind, item) {
        (
            ContextMenuKind::Tab {
                session_idx,
                tab_idx,
            },
            Some("New tab"),
        ) => {
            state.focus_session_tab(session_idx, tab_idx);
            open_new_tab_dialog(state);
        }
        (
            ContextMenuKind::Tab {
                session_idx,
                tab_idx,
            },
            Some("Rename"),
        ) => {
            state.focus_session_tab(session_idx, tab_idx);
            open_rename_active_tab(state, false);
        }
        (
            ContextMenuKind::Tab {
                session_idx,
                tab_idx,
            },
            Some("Synchronize panes"),
        ) => {
            state.focus_session_tab(session_idx, tab_idx);
            state.toggle_synchronized_input();
            state.mode = Mode::Terminal;
        }
        (
            ContextMenuKind::Tab {
                session_idx,
                tab_idx,
            },
            Some("Close"),
        ) => {
            state.focus_session_tab(session_idx, tab_idx);
            if !state.close_tab() {
                leave_modal(state);
            }
        }
        (ContextMenuKind::Pane { pane_id, .. }, Some("Rename pane")) => {
            open_rename_pane(state, pane_id);
        }
        (ContextMenuKind::Pane { pane_id, .. }, Some("Clear pane name")) => {
            if state.focus_session_pane(pane_id) {
                if let Some(ws) = state.session() {
                    if let Some(terminal_id) = ws
                        .pane_state(pane_id)
                        .map(|pane| pane.attached_terminal_id.clone())
                    {
                        if let Some(terminal) = state.terminals.get_mut(&terminal_id) {
                            terminal.clear_manual_label();
                            state.mark_session_dirty();
                        }
                    }
                }
            }
            state.mode = Mode::Terminal;
        }
        (ContextMenuKind::Pane { pane_id, .. }, Some("Split vertical")) => {
            state.focus_session_pane(pane_id);
            state.split_pane(terminal_runtimes, Direction::Horizontal);
            state.mode = Mode::Terminal;
        }
        (ContextMenuKind::Pane { pane_id, .. }, Some("Split horizontal")) => {
            state.focus_session_pane(pane_id);
            state.split_pane(terminal_runtimes, Direction::Vertical);
            state.mode = Mode::Terminal;
        }
        (ContextMenuKind::Pane { pane_id, .. }, Some("Zoom")) => {
            state.focus_session_pane(pane_id);
            state.toggle_zoom();
            state.mode = Mode::Terminal;
        }
        (ContextMenuKind::Pane { pane_id, .. }, Some("Move to new tab")) => {
            state.focus_session_pane(pane_id);
            state.break_focused_pane();
            state.mode = Mode::Terminal;
        }
        (ContextMenuKind::Pane { pane_id, .. }, Some("Paste buffer")) => {
            state.focus_session_pane(pane_id);
            state.open_paste_buffer_picker();
        }
        (ContextMenuKind::Pane { pane_id, .. }, Some("Close pane")) => {
            state.focus_session_pane(pane_id);
            if !state.close_pane() {
                leave_modal(state);
            }
        }
        _ => leave_modal(state),
    }
}

pub(crate) fn handle_context_menu_key(
    state: &mut AppState,
    terminal_runtimes: &mut crate::terminal::TerminalRuntimeRegistry,
    key: KeyEvent,
) {
    if is_plain_quit_key(&key) {
        state.context_menu = None;
        leave_modal(state);
        return;
    }
    if is_prev_list_key(&key) {
        if let Some(menu) = &mut state.context_menu {
            menu.list.move_prev();
        }
        return;
    }
    if is_next_list_key(&key) {
        if let Some(menu) = &mut state.context_menu {
            menu.list.move_next(menu.items().len());
        }
        return;
    }
    match key.code {
        KeyCode::Esc => {
            state.context_menu = None;
            leave_modal(state);
        }
        KeyCode::Up => {
            if let Some(menu) = &mut state.context_menu {
                menu.list.move_prev();
            }
        }
        KeyCode::Down => {
            if let Some(menu) = &mut state.context_menu {
                menu.list.move_next(menu.items().len());
            }
        }
        KeyCode::Enter => {
            if let Some(menu) = state.context_menu.take() {
                let idx = menu.list.highlighted;
                apply_context_menu_action(state, terminal_runtimes, menu, idx);
            }
        }
        _ => {}
    }
}

impl AppState {
    pub(super) fn global_menu_item_at(&self, col: u16, row: u16) -> Option<GlobalMenuAction> {
        let rect = self.global_menu_rect();
        if col <= rect.x
            || col >= rect.x + rect.width.saturating_sub(1)
            || row <= rect.y
            || row >= rect.y + rect.height.saturating_sub(1)
        {
            return None;
        }
        let idx = (row - rect.y - 1) as usize;
        global_menu_actions(self).get(idx).copied()
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;

    use super::super::{capture_snapshot, state_with_workspaces};
    use super::*;

    #[test]
    fn custom_resize_key_exits_resize_mode() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::Resize;
        state.keybinds.resize_mode = crate::config::ActionKeybinds::prefix("g");

        handle_resize_key(
            &mut state,
            TerminalKey::new(KeyCode::Char('g'), KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::Terminal);
    }

    #[test]
    fn direct_resize_key_exits_resize_mode() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::Resize;
        state.keybinds.resize_mode = crate::config::ActionKeybinds::direct("ctrl+alt+r");

        handle_resize_key(
            &mut state,
            TerminalKey::new(
                KeyCode::Char('r'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
        );

        assert_eq!(state.mode, Mode::Terminal);
    }

    #[test]
    fn resize_key_exit_matches_enhanced_shifted_punctuation() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::Resize;
        state.keybinds.resize_mode = crate::config::ActionKeybinds::prefix("?");

        handle_resize_key(
            &mut state,
            TerminalKey::new(KeyCode::Char('/'), KeyModifiers::SHIFT)
                .with_shifted_codepoint('?' as u32),
        );

        assert_eq!(state.mode, Mode::Terminal);
    }

    #[test]
    fn update_confirm_enter_stays_open_while_installing() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::UpdateConfirm;
        state.update.available = Some(crate::update::UpdateRelease {
            version: "0.2.0".to_string(),
            tag: "v0.2.0".to_string(),
            asset_name: "gmux-linux-x86_64.tar.gz".to_string(),
        });

        handle_update_confirm_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::UpdateConfirm);
        assert!(state.request_start_self_update);
        assert!(state.update.installing);
        assert_eq!(state.update.message.as_deref(), Some("updating gmux"));
    }

    #[test]
    fn update_confirm_ignores_escape_while_installing() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::UpdateConfirm;
        state.update.installing = true;

        handle_update_confirm_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::UpdateConfirm);
    }

    #[test]
    fn detach_requests_client_detach_in_persistence_mode() {
        let mut state = state_with_workspaces(&["test"]);
        state.detach_exits = false;

        request_detach(&mut state);

        assert!(state.detach_requested);
        assert!(!state.should_quit);
    }

    #[test]
    fn detach_exits_in_no_session_mode() {
        let mut state = state_with_workspaces(&["test"]);
        state.detach_exits = true;

        request_detach(&mut state);

        assert!(state.should_quit);
        assert!(!state.detach_requested);
    }

    #[test]
    fn rename_modal_keyboard_and_mouse_share_actions() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::RenameTab;
        state.name_input = "hello".into();

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert!(state.name_input.is_empty());

        state.name_input = "renamed".into();
        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );
        assert_eq!(state.mode, Mode::Terminal);
        assert_eq!(state.sessions[0].tabs[0].display_name(), "renamed");
        let snapshot = capture_snapshot(&state);
        assert_eq!(snapshot.tabs[0].custom_name.as_deref(), Some("renamed"));

        state.view.sidebar_rect = Rect::new(0, 0, 26, 20);
        state.view.terminal_area = Rect::new(26, 0, 80, 20);
        state.mode = Mode::RenameTab;
        state.name_input = "mouse".into();
        let inner = state.rename_modal_inner().unwrap();
        let (save, _, _) = crate::ui::rename_button_rects(inner);
        let action = modal_action_from_buttons(save.x, save.y, &[(save, ModalAction::Save)]);
        assert_eq!(action, Some(ModalAction::Save));
    }

    #[test]
    fn tab_rename_updates_captured_snapshot() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::RenameTab;
        state.name_input = "logs".into();

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        let snapshot = capture_snapshot(&state);
        assert_eq!(snapshot.tabs[0].custom_name.as_deref(), Some("logs"));
    }

    #[test]
    fn tab_rename_collapses_legacy_active_workspace_to_session_tab() {
        let mut state = state_with_workspaces(&["one", "two"]);
        state.active_session = Some(1);
        state.selected_session = 1;
        state.mode = Mode::RenameTab;
        state.name_input = "deploy".into();

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        assert_eq!(state.sessions.len(), 1);
        assert_eq!(state.active_session, Some(0));
        assert_eq!(state.sessions[0].active_tab, 1);
        assert_eq!(state.sessions[0].tabs[1].display_name(), "deploy");
        let snapshot = capture_snapshot(&state);
        assert_eq!(snapshot.tabs[1].custom_name.as_deref(), Some("deploy"));
    }

    #[test]
    fn pane_rename_collapses_legacy_workspace_target() {
        let mut state = state_with_workspaces(&["one", "two"]);
        let target_pane = state.sessions[1].tabs[0].root_pane;
        let terminal_id = state.sessions[1]
            .pane_state(target_pane)
            .unwrap()
            .attached_terminal_id
            .clone();
        state.ensure_test_terminals();
        state.active_session = Some(0);
        state.selected_session = 0;
        state.mode = Mode::RenamePane;
        state.rename_pane_target = Some(target_pane);
        state.name_input = "database".into();

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        assert_eq!(state.sessions.len(), 1);
        assert!(state.sessions[0].pane_state(target_pane).is_some());
        assert_eq!(
            state
                .terminals
                .get(&terminal_id)
                .unwrap()
                .manual_label
                .as_deref(),
            Some("database")
        );
    }

    #[test]
    fn context_menu_clear_pane_name_collapses_legacy_workspace_target() {
        let mut state = state_with_workspaces(&["one", "two"]);
        let target_pane = state.sessions[1].tabs[0].root_pane;
        let terminal_id = state.sessions[1]
            .pane_state(target_pane)
            .unwrap()
            .attached_terminal_id
            .clone();
        state.ensure_test_terminals();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_manual_label("database".into());
        state.active_session = Some(0);
        state.selected_session = 0;
        state.mode = Mode::ContextMenu;
        state.context_menu = Some(ContextMenuState {
            kind: ContextMenuKind::Pane {
                pane_id: target_pane,
                has_manual_label: true,
            },
            x: 2,
            y: 2,
            list: MenuListState::new(1),
        });

        handle_context_menu_key(
            &mut state,
            &mut crate::terminal::TerminalRuntimeRegistry::new(),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        assert_eq!(state.sessions.len(), 1);
        assert!(state.sessions[0].pane_state(target_pane).is_some());
        assert!(state
            .terminals
            .get(&terminal_id)
            .unwrap()
            .manual_label
            .is_none());
    }

    #[test]
    fn rename_cancel_returns_to_terminal_when_workspace_is_active() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::RenameTab;
        state.name_input = "test".into();

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::Terminal);
        assert!(state.name_input.is_empty());
    }

    #[test]
    fn rename_modal_replaces_prefilled_text_on_first_type() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::RenameTab;
        state.name_input = "2".into();
        state.name_input_replace_on_type = true;

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::empty()),
        );
        assert_eq!(state.name_input, "n");
        assert!(!state.name_input_replace_on_type);

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::empty()),
        );
        assert_eq!(state.name_input, "ne");
    }

    #[test]
    fn rename_modal_handles_line_editing_shortcuts() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::RenameTab;
        state.name_input = "website zero".into();

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::empty()),
        );
        assert_eq!(state.name_input, "website zer");

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        assert_eq!(state.name_input, "website ");

        state.name_input = "website-zero".into();
        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT),
        );
        assert_eq!(state.name_input, "website-");

        state.name_input = "website-zero".into();
        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.name_input, "website-");

        state.name_input = "website-zero".into();
        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.name_input, "website-");

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::SUPER),
        );
        assert!(state.name_input.is_empty());

        state.name_input = "website zero".into();
        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );
        assert!(state.name_input.is_empty());
    }

    #[test]
    fn rename_modal_does_not_insert_modified_shortcut_chars() {
        let mut state = state_with_workspaces(&["test"]);
        state.mode = Mode::RenameTab;
        state.name_input = "website".into();

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.name_input, "website");

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::SHIFT),
        );
        assert_eq!(state.name_input, "websiteZ");
    }

    #[test]
    fn open_rename_active_tab_can_prefill_default_new_tab_name() {
        let mut state = state_with_workspaces(&["test"]);
        state.sessions[0].test_add_tab(None);
        state.sessions[0].switch_tab(1);

        open_rename_active_tab(&mut state, true);

        assert_eq!(state.mode, Mode::RenameTab);
        assert_eq!(state.name_input, "2");
        assert!(state.name_input_replace_on_type);
    }

    #[test]
    fn cancel_new_tab_dialog_leaves_workspace_unchanged() {
        let mut state = state_with_workspaces(&["test"]);
        open_new_tab_dialog(&mut state);

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::Terminal);
        assert!(!state.creating_new_tab);
        assert!(!state.request_new_tab);
        assert!(state.requested_new_tab_name.is_none());
        assert_eq!(state.sessions[0].tabs.len(), 1);
    }

    #[test]
    fn saving_new_tab_dialog_requests_creation_with_name() {
        let mut state = state_with_workspaces(&["test"]);
        open_new_tab_dialog(&mut state);
        state.name_input = "logs".into();
        state.name_input_replace_on_type = false;

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::Terminal);
        assert!(!state.creating_new_tab);
        assert!(state.request_new_tab);
        assert_eq!(state.requested_new_tab_name.as_deref(), Some("logs"));
    }

    #[test]
    fn saving_new_tab_dialog_with_default_name_keeps_tab_auto_named() {
        let mut state = state_with_workspaces(&["test"]);
        open_new_tab_dialog(&mut state);

        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::Terminal);
        assert!(!state.creating_new_tab);
        assert!(state.request_new_tab);
        assert!(state.requested_new_tab_name.is_none());
    }

    #[test]
    fn closing_first_auto_tab_resets_remaining_auto_tab_and_next_prompt() {
        let mut state = state_with_workspaces(&["test"]);
        open_new_tab_dialog(&mut state);
        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        state.sessions[0].test_add_tab(state.requested_new_tab_name.as_deref());
        state.request_new_tab = false;
        state.requested_new_tab_name = None;

        state.sessions[0].close_tab(0);
        state.sessions[0].switch_tab(0);

        assert_eq!(state.sessions[0].tabs[0].display_name(), "1");
        assert!(state.sessions[0].tabs[0].custom_name.is_none());

        open_new_tab_dialog(&mut state);
        assert_eq!(state.name_input, "2");
    }

    #[test]
    fn renaming_auto_tab_to_its_default_number_keeps_it_auto_named() {
        let mut state = state_with_workspaces(&["test"]);
        state.sessions[0].test_add_tab(None);
        state.sessions[0].switch_tab(1);

        open_rename_active_tab(&mut state, false);
        handle_rename_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::Terminal);
        assert!(state.sessions[0].tabs[1].custom_name.is_none());
        assert_eq!(state.sessions[0].tabs[1].display_name(), "2");
    }

    #[test]
    fn confirm_close_keyboard_actions_are_direct_not_focused() {
        let mut state = state_with_workspaces(&["a", "b"]);
        state.mode = Mode::ConfirmClose;
        state.selected_session = 1;

        handle_confirm_close_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
        );
        assert_eq!(state.mode, Mode::Navigate);
        assert_eq!(state.sessions.len(), 2);

        state.mode = Mode::ConfirmClose;
        handle_confirm_close_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
        );
        assert!(state.sessions.is_empty());
    }

    #[test]
    fn q_cancels_confirm_close() {
        let mut state = state_with_workspaces(&["a", "b"]);
        state.mode = Mode::ConfirmClose;

        handle_confirm_close_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()),
        );

        assert_eq!(state.mode, Mode::Navigate);
        assert_eq!(state.sessions.len(), 2);
    }

    #[test]
    fn global_menu_supports_ctrl_navigation_and_q_close() {
        let mut state = state_with_workspaces(&["test"]);
        open_global_menu(&mut state);

        handle_global_menu_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.global_menu.highlighted, 1);

        handle_global_menu_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.global_menu.highlighted, 0);

        handle_global_menu_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()),
        );
        assert_eq!(state.mode, Mode::Terminal);
    }

    #[test]
    fn keybind_help_supports_ctrl_navigation_and_q_close() {
        let mut state = state_with_workspaces(&["test"]);
        crate::ui::compute_view(&mut state, Rect::new(0, 0, 90, 12));
        open_keybind_help(&mut state);

        handle_keybind_help_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.keybind_help.scroll, 1);

        handle_keybind_help_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.keybind_help.scroll, 0);

        handle_keybind_help_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()),
        );
        assert_eq!(state.mode, Mode::Terminal);
    }

    #[test]
    fn context_menu_supports_vim_ctrl_navigation_and_q_close() {
        let mut state = state_with_workspaces(&["test"]);
        let pane_id = state.sessions[0].tabs[0].root_pane;
        state.mode = Mode::ContextMenu;
        state.context_menu = Some(ContextMenuState {
            kind: ContextMenuKind::Pane {
                pane_id,
                has_manual_label: false,
            },
            x: 1,
            y: 1,
            list: MenuListState::new(0),
        });
        let mut terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();

        handle_context_menu_key(
            &mut state,
            &mut terminal_runtimes,
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty()),
        );
        assert_eq!(state.context_menu.as_ref().unwrap().list.highlighted, 1);

        handle_context_menu_key(
            &mut state,
            &mut terminal_runtimes,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.context_menu.as_ref().unwrap().list.highlighted, 0);

        handle_context_menu_key(
            &mut state,
            &mut terminal_runtimes,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()),
        );
        assert_eq!(state.mode, Mode::Terminal);
        assert!(state.context_menu.is_none());
    }

    #[test]
    fn navigator_opens_search_first_and_treats_j_and_g_as_search_text() {
        let mut state = state_with_workspaces(&["one", "two"]);
        state.open_navigator();
        let selected = state.navigator.selected;
        let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();

        assert!(state.navigator.search_focused);

        handle_navigator_key(
            &mut state,
            &terminal_runtimes,
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty()),
        );
        assert_eq!(state.navigator.query, "j");
        assert_eq!(state.navigator.selected, 0);

        handle_navigator_key(
            &mut state,
            &terminal_runtimes,
            KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT),
        );
        assert_eq!(state.navigator.query, "jG");
        assert_eq!(state.navigator.selected, 0);

        state.navigator.query.clear();
        state.navigator.selected = selected;
        handle_navigator_key(
            &mut state,
            &terminal_runtimes,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.navigator.selected, selected + 1);
    }

    #[test]
    fn navigator_search_escape_clears_before_closing() {
        let mut state = state_with_workspaces(&["test"]);
        state.open_navigator();
        state.navigator.query = "shell".into();
        let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();

        handle_navigator_key(
            &mut state,
            &terminal_runtimes,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
        );
        assert_eq!(state.mode, Mode::Navigator);
        assert!(state.navigator.search_focused);
        assert!(state.navigator.query.is_empty());

        handle_navigator_key(
            &mut state,
            &terminal_runtimes,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
        );
        assert_eq!(state.mode, Mode::Terminal);
    }

    #[test]
    fn navigator_normal_mode_no_longer_uses_j_k_or_g() {
        let mut state = state_with_workspaces(&["one", "two"]);
        state.open_navigator();
        state.navigator.search_focused = false;
        state.navigator.selected = 0;
        let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();

        handle_navigator_key(
            &mut state,
            &terminal_runtimes,
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty()),
        );
        assert_eq!(state.navigator.selected, 0);

        handle_navigator_key(
            &mut state,
            &terminal_runtimes,
            KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT),
        );
        assert_eq!(state.navigator.selected, 0);

        handle_navigator_key(
            &mut state,
            &terminal_runtimes,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        );
        assert_eq!(state.navigator.selected, 1);
    }
}
