//! Seeded fuzz-style coverage for UI geometry and input handling.
//!
//! Drives the same key, mouse, resize and render paths as the headless server,
//! concentrating on windows far smaller than any overlay was designed for.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};

use crossterm::event::{
    KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Direction, Rect};

use super::settings::open_settings_at_page;
use crate::app::state::{
    AppState, CopyFeedback, Mode, SettingsPage, ToastKind, ToastNotification, ToastTarget,
};
use crate::app::App;
use crate::input::TerminalKey;
use crate::raw_input::RawInputEvent;
use crate::terminal::TerminalRuntime;
use crate::workspace::Workspace;

const SEEDS: u64 = 8;
const STEPS_PER_SEED: usize = 400;
const TRACE_LEN: usize = 16;

const SETTINGS_PAGES: &[SettingsPage] = &[
    SettingsPage::Main,
    SettingsPage::Theme,
    SettingsPage::ThemePicker,
    SettingsPage::ThemeCustom,
    SettingsPage::Notifications,
    SettingsPage::ToastDelivery,
    SettingsPage::Terminal,
    SettingsPage::ShellMode,
    SettingsPage::NewTerminalCwd,
    SettingsPage::Interface,
    SettingsPage::PanePanelScope,
    SettingsPage::WindowSize,
    SettingsPage::Mouse,
    SettingsPage::RightClickPassthroughModifier,
    SettingsPage::Remote,
    SettingsPage::Advanced,
    SettingsPage::Experiments,
    SettingsPage::CjkImeCursorShape,
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // SplitMix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }

    fn size(&mut self) -> (u16, u16) {
        match self.below(10) {
            0 => (self.below(3) as u16, self.below(3) as u16),
            1..=5 => (self.below(13) as u16, self.below(9) as u16),
            6 => (self.below(13) as u16, 24),
            7 => (80, self.below(9) as u16),
            8 => (self.below(90) as u16, self.below(30) as u16),
            _ => (120, 40),
        }
    }
}

fn insert_runtimes(app: &mut App) {
    app.state.ensure_test_terminals();
    let missing = app
        .state
        .terminals
        .keys()
        .filter(|id| app.terminal_runtimes.get(id).is_none())
        .cloned()
        .collect::<Vec<_>>();
    for terminal_id in missing {
        let mut screen = String::new();
        for line in 0..60 {
            screen.push_str(&format!("line {line} 漢字 e\u{301} text\r\n"));
        }
        app.terminal_runtimes.insert(
            terminal_id,
            TerminalRuntime::test_with_scrollback_bytes(20, 6, 64 * 1024, screen.as_bytes()),
        );
    }
}

fn rebuild_session(app: &mut App) {
    let mut session = Workspace::test_new("fuzz");
    session.test_split(Direction::Horizontal);
    session.test_split(Direction::Vertical);
    session.test_add_tab(Some("second"));
    session.test_add_tab(Some("a much longer tab name 漢字"));
    app.state.sessions = vec![session];
    app.state.active_session = Some(0);
    app.state.selected_session = 0;
    app.state.mode = Mode::Terminal;
    insert_runtimes(app);
}

fn fuzz_app() -> App {
    let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(
        &crate::config::Config::default(),
        true,
        None,
        api_rx,
        crate::api::EventHub::default(),
    );
    // Splitting must fail to spawn instead of leaking shells from the test.
    app.state.default_shell = "/nonexistent/gmux-fuzz-shell".to_string();
    app.state.keybinds.view_scrollback.bindings.clear();
    app.state.keybinds.edit_scrollback.bindings.clear();
    app.state.keybinds.custom_commands.clear();
    rebuild_session(&mut app);
    app
}

fn random_key(rng: &mut Rng, mode: Mode, searching: bool) -> TerminalKey {
    let code = match rng.below(20) {
        0 => KeyCode::Esc,
        1 | 2 => KeyCode::Enter,
        3 => KeyCode::Tab,
        4 => KeyCode::BackTab,
        5 => KeyCode::Up,
        6 | 7 => KeyCode::Down,
        8 => KeyCode::Left,
        9 => KeyCode::Right,
        10 => KeyCode::PageUp,
        11 => KeyCode::PageDown,
        12 => KeyCode::Home,
        13 => KeyCode::End,
        14 => KeyCode::Backspace,
        15 => KeyCode::Char(rng.pick(&['漢', 'é', '/', '?', '$', '^', '%', ' '])),
        _ => KeyCode::Char((b'a' + rng.below(26) as u8) as char),
    };
    let modifiers = rng.pick(&[
        KeyModifiers::empty(),
        KeyModifiers::empty(),
        KeyModifiers::SHIFT,
        KeyModifiers::CONTROL,
        KeyModifiers::ALT,
    ]);
    // Copy mode opens scrollback in a spawned pager or editor.
    let code = match code {
        KeyCode::Char('o') if mode == Mode::Copy && !searching => KeyCode::Char('v'),
        code => code,
    };
    TerminalKey::new(code, modifiers).with_kind(KeyEventKind::Press)
}

fn random_mouse(rng: &mut Rng, (cols, rows): (u16, u16)) -> MouseEvent {
    let kind = match rng.below(12) {
        0..=3 => MouseEventKind::Down(MouseButton::Left),
        4 | 5 => MouseEventKind::Drag(MouseButton::Left),
        6 => MouseEventKind::Up(MouseButton::Left),
        7 => MouseEventKind::Down(MouseButton::Right),
        8 => MouseEventKind::Moved,
        9 => MouseEventKind::ScrollUp,
        10 => MouseEventKind::ScrollDown,
        _ => MouseEventKind::Up(MouseButton::Right),
    };
    let coordinate = |rng: &mut Rng, limit: u16| match rng.below(20) {
        0 => u16::MAX,
        1 => limit,
        _ => rng.below(u64::from(limit.max(1))) as u16,
    };
    MouseEvent {
        kind,
        column: coordinate(rng, cols),
        row: coordinate(rng, rows),
        // Control-click opens URLs on the host desktop.
        modifiers: rng.pick(&[KeyModifiers::empty(), KeyModifiers::SHIFT]),
    }
}

fn force_mode(app: &mut App, rng: &mut Rng) {
    let state: &mut AppState = &mut app.state;
    let focused = state.session().and_then(|ws| ws.focused_pane_id());
    match rng.below(16) {
        0 | 1 => state.open_navigator_from(&app.terminal_runtimes),
        2 | 3 => open_settings_at_page(state, rng.pick(SETTINGS_PAGES)),
        4 => super::modal::open_keybind_help(state),
        5 => super::modal::open_global_menu(state),
        6 => state.mode = Mode::Onboarding,
        7 => {
            state.update.available = Some(crate::update::UpdateRelease {
                version: "9.9.9".to_string(),
                tag: "v9.9.9".to_string(),
                asset_name: "gmux.tar.gz".to_string(),
            });
            state.update.installing = false;
            state.mode = Mode::UpdateConfirm;
        }
        8 => {
            state.update.message = Some("update failed for a rather long reason".to_string());
            state.mode = Mode::UpdateMessage;
        }
        9 => super::modal::open_rename_active_tab(state, false),
        10 => {
            if let Some(pane_id) = focused {
                super::modal::open_rename_pane(state, pane_id);
            }
        }
        11 => state.mode = Mode::ConfirmClose,
        12 => state.enter_copy_mode(&app.terminal_runtimes),
        13 => state.mode = rng.pick(&[Mode::Navigate, Mode::Prefix, Mode::Resize]),
        14 => super::modal::open_new_tab_dialog(state),
        _ => {
            state.config_diagnostic = rng
                .chance(50)
                .then(|| "config.toml has an invalid keybinding".to_string());
            state.copy_feedback = rng.chance(50).then(|| CopyFeedback {
                message: "copied to clipboard".to_string(),
            });
            let target = state.session().map(|ws| ws.id.clone()).zip(focused);
            state.toast = rng.chance(50).then(|| ToastNotification {
                kind: ToastKind::Finished,
                title: "a toast title".to_string(),
                context: "context for the toast".to_string(),
                target: target.map(|(session_id, pane_id)| ToastTarget {
                    session_id,
                    pane_id,
                }),
            });
        }
    }
}

fn render(app: &mut App, (cols, rows): (u16, u16)) {
    let area = Rect::new(0, 0, cols, rows);
    let (buffer, cursor) = crate::server::render_stream::render_virtual_with_runtime_registry(
        &mut app.state,
        &app.terminal_runtimes,
        area,
        true,
        crate::kitty_graphics::HostCellSize::default(),
    );
    let hyperlinks =
        crate::server::render_stream::visible_hyperlinks(&app.state, &app.terminal_runtimes);
    let decorations =
        crate::server::render_stream::visible_decorations(&app.state, &app.terminal_runtimes);
    let _ = crate::protocol::FrameData::from_ratatui_buffer_with_hyperlinks_and_decorations(
        &buffer,
        cursor,
        &hyperlinks,
        &decorations,
    );
}

fn step(app: &mut App, rng: &mut Rng, size: &mut (u16, u16), trace: &mut VecDeque<String>) {
    let mut note = |entry: String| {
        if trace.len() == TRACE_LEN {
            trace.pop_front();
        }
        trace.push_back(entry);
    };
    match rng.below(10) {
        0 | 1 => {
            *size = rng.size();
            note(format!("resize {size:?}"));
            render(app, *size);
        }
        2 => {
            force_mode(app, rng);
            note(format!("force mode {:?}", app.state.mode));
        }
        3..=5 => {
            let key = random_key(rng, app.state.mode, app.state.copy_mode_search.active);
            note(format!("key {key:?} in {:?}", app.state.mode));
            app.route_client_events(vec![RawInputEvent::Key(key)], true);
        }
        6..=8 => {
            let mouse = random_mouse(rng, *size);
            note(format!("mouse {mouse:?} in {:?}", app.state.mode));
            app.route_client_events(vec![RawInputEvent::Mouse(mouse)], true);
        }
        _ => {
            note("paste".to_string());
            app.route_client_events(vec![RawInputEvent::Paste("p漢".to_string())], true);
        }
    }
    if app.state.session().is_none_or(|ws| ws.tabs.is_empty()) {
        rebuild_session(app);
    }
    if rng.chance(40) {
        note(format!("render {size:?} in {:?}", app.state.mode));
        render(app, *size);
    }
}

fn tokio_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

struct ConfigPathOverride(std::path::PathBuf);

impl ConfigPathOverride {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("gmux-ui-fuzz-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, dir.join("config.toml"));
        Self(dir)
    }
}

impl Drop for ConfigPathOverride {
    fn drop(&mut self) {
        std::env::remove_var(crate::config::CONFIG_PATH_ENV_VAR);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ui_survives_random_keys_mouse_and_tiny_resizes() {
    let _guard = crate::test_support::env_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Settings actions persist to the config file.
    let _config_path = ConfigPathOverride::new();
    let runtime = tokio_runtime();
    let _entered = runtime.enter();

    let mut failures = Vec::new();
    for seed in 0..SEEDS {
        let mut rng = Rng(seed);
        let mut app = fuzz_app();
        let mut size = (80, 24);
        let mut trace = VecDeque::new();
        for index in 0..STEPS_PER_SEED {
            let result = catch_unwind(AssertUnwindSafe(|| {
                step(&mut app, &mut rng, &mut size, &mut trace);
            }));
            if result.is_err() {
                failures.push(format!("seed {seed} step {index}: {trace:#?}"));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn every_overlay_renders_at_every_tiny_size() {
    let runtime = tokio_runtime();
    let _entered = runtime.enter();
    let mut app = fuzz_app();
    let all_modes = [
        Mode::Onboarding,
        Mode::Navigate,
        Mode::Prefix,
        Mode::Copy,
        Mode::Terminal,
        Mode::RenameTab,
        Mode::RenamePane,
        Mode::Resize,
        Mode::ConfirmClose,
        Mode::ContextMenu,
        Mode::Settings,
        Mode::GlobalMenu,
        Mode::KeybindHelp,
        Mode::Navigator,
        Mode::UpdateConfirm,
        Mode::UpdateMessage,
    ];
    let mut failures = Vec::new();
    for mobile_width_threshold in [0, 200] {
        app.state.mobile_width_threshold = mobile_width_threshold;
        for mode in all_modes {
            for cols in 0..12 {
                for rows in 0..12 {
                    app.state.mode = mode;
                    app.state.context_menu =
                        (mode == Mode::ContextMenu).then(|| crate::app::state::ContextMenuState {
                            kind: crate::app::state::ContextMenuKind::Tab {
                                session_idx: 0,
                                tab_idx: 0,
                            },
                            x: 60,
                            y: 20,
                            list: crate::app::state::MenuListState::new(0),
                        });
                    let result = catch_unwind(AssertUnwindSafe(|| render(&mut app, (cols, rows))));
                    if result.is_err() {
                        failures.push(format!("{mode:?} at {cols}x{rows}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
