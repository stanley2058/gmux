use super::*;

use crate::app::AppState;
use crate::protocol::CursorState;

static TEST_SERVER_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(super) fn test_headless_server() -> HeadlessServer {
    let config = crate::config::Config::default();
    let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = crate::app::App::new(&config, true, None, api_rx, api::EventHub::default());
    app.local_terminal_notifications = false;

    let dir = std::path::PathBuf::from("/tmp").join(format!(
        "hh-{}-{}-{}",
        std::process::id(),
        TEST_SERVER_COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::create_dir_all(&dir);
    let socket_path = dir.join("client.sock");
    let _ = fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path).expect("bind test listener");
    let client_socket_identity =
        socket_file_identity(&socket_path).expect("test listener socket identity");
    let (server_event_tx, server_event_rx) = mpsc::channel(64);
    let (server_input_tx, server_input_rx) = input_queue::channel();
    let server_keybindings = app_keybindings(&app);
    let next_client_id = Arc::new(AtomicU64::new(1));
    let should_quit = Arc::new(AtomicBool::new(false));
    let client_acceptor = ClientAcceptor::start(
        listener,
        ClientAcceptContext {
            next_client_id: next_client_id.clone(),
            should_quit: should_quit.clone(),
            server_event_tx: server_event_tx.clone(),
            server_input_tx: server_input_tx.clone(),
        },
    )
    .expect("start test acceptor");

    HeadlessServer {
        app,
        api_tx: None,
        api_server: None,
        client_acceptor,
        client_socket_path: socket_path,
        client_socket_identity,
        clients: HashMap::new(),
        next_client_id,
        foreground_client_id: None,
        server_keybindings,
        server_config_diagnostic: None,
        server_config_diagnostic_without_keybindings: None,
        terminal_attach_owners: HashMap::new(),
        next_activity_stamp: 1,
        effective_size: (MIN_COLS, MIN_ROWS),
        last_foreground_size: None,
        latency_critical_client_id: None,
        next_app_snapshot_generation: 1,
        last_app_frame: None,
        shutting_down: false,
        handoff_in_progress: false,
        handoff_committed: false,
        recovering_until: None,
        #[cfg(test)]
        injected_panics: Default::default(),
        handoff_restored: false,
        pending_handoff_repaint_nudge: false,
        should_quit,
        server_event_rx,
        server_event_tx,
        server_input_rx,
        server_input_tx,
        focused_input_pane_id: None,
        focused_input_deadline: None,
        latency_background_render_at: None,
        latency_background_dirty: false,
        public_sockets_retry_at: None,
    }
}

pub(super) fn test_workspace(name: &str) -> crate::workspace::Workspace {
    let mut workspace = crate::workspace::Workspace::test_new(name);
    if let Some(tab) = workspace.tabs.get_mut(0) {
        tab.custom_name = Some(name.to_string());
    }
    workspace
}

fn default_session_env_guard() -> std::sync::MutexGuard<'static, ()> {
    let guard = crate::test_support::env_lock();
    std::env::remove_var(crate::session::SESSION_ENV_VAR);
    crate::session::clear_explicit_session_for_test();
    guard
}

fn read_server_message(bytes: Vec<u8>) -> ServerMessage {
    let mut cursor = std::io::Cursor::new(bytes);
    protocol::read_message(&mut cursor, protocol::MAX_GRAPHICS_FRAME_SIZE)
        .expect("decode server message")
}

pub(super) struct ReceivedFrame {
    pub(super) frame: FrameData,
    debug_timing: Option<FrameDebugTiming>,
}

impl std::ops::Deref for ReceivedFrame {
    type Target = FrameData;

    fn deref(&self) -> &FrameData {
        &self.frame
    }
}

impl ReceivedFrame {
    fn new(update: protocol::FrameUpdate) -> Self {
        Self {
            frame: update
                .apply(None)
                .expect("test receiver returns full frames"),
            debug_timing: update.debug_timing,
        }
    }
}

fn blank_render_job() -> RenderJob {
    RenderJob {
        frame: Arc::new(FrameData::from_cells(
            vec![protocol::CellData::plain(" "); 80 * 24],
            80,
            24,
        )),
        graphics: Default::default(),
        images_shown: false,
        graphics_base: None,
        target_size: (80, 24),
        debug_timing: None,
    }
}

pub(super) fn read_server_frame(bytes: Vec<u8>) -> ReceivedFrame {
    match read_server_message(bytes) {
        ServerMessage::Frame(update) => ReceivedFrame::new(update),
        other => panic!("expected frame, got {other:?}"),
    }
}

fn recv_server_frame_within(rx: &RenderReceiver, timeout: Duration, label: &str) -> ReceivedFrame {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for {label}");
        let remaining = deadline.saturating_duration_since(now);
        match read_server_message(rx.recv_timeout(remaining).expect(label)) {
            ServerMessage::Frame(update) => return ReceivedFrame::new(update),
            ServerMessage::Terminal(_) => panic!("expected frame for {label}, got terminal"),
            _ => continue,
        }
    }
}

fn test_client_input(client_id: u64, data: impl Into<Vec<u8>>) -> ServerEvent {
    ServerEvent::ClientInput {
        client_id,
        data: data.into(),
        received_at: Instant::now(),
    }
}

fn test_attach_wheel_scroll(
    client_id: u64,
    direction: AttachScrollDirection,
    lines: u16,
) -> ServerEvent {
    ServerEvent::ClientAttachScroll {
        client_id,
        source: AttachScrollSource::Wheel,
        direction,
        lines,
        column: Some(0),
        row: Some(0),
        modifiers: 0,
    }
}

fn frame_text(frame: &FrameData) -> String {
    frame
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn read_server_shutdown_reason(bytes: Vec<u8>) -> Option<String> {
    match read_server_message(bytes) {
        ServerMessage::ServerShutdown { reason } => reason,
        other => panic!("expected shutdown, got {other:?}"),
    }
}

/// Runs the loop until its next good frame asks it to quit.
async fn run_loop_until_rendered(server: &mut HeadlessServer) -> io::Result<()> {
    server.injected_panics.quit_once_rendered = Some(server.should_quit.clone());
    tokio::time::timeout(Duration::from_secs(20), server.run_loop())
        .await
        .expect("loop renders and quits")
}

#[tokio::test]
async fn main_loop_survives_a_panic_while_handling_events() {
    let mut server = test_headless_server();
    server.injected_panics.events = 1;

    run_loop_until_rendered(&mut server).await.unwrap();

    assert_eq!(server.injected_panics.events, 0);
}

#[tokio::test]
async fn main_loop_retries_frames_and_closes_overlays_after_render_panics() {
    let mut server = test_headless_server();
    server.app.state.sessions = vec![test_workspace("work")];
    server.app.state.active_session = Some(0);
    server.app.state.mode = crate::app::Mode::Settings;
    server.injected_panics.renders = 2;

    run_loop_until_rendered(&mut server).await.unwrap();

    assert_eq!(server.injected_panics.renders, 0);
    assert_eq!(server.app.state.mode, crate::app::Mode::Terminal);
}

struct GaveUp {
    result: io::Result<()>,
    session_file: String,
    backups: Vec<String>,
}

/// Runs a server with its own config directory until panics stop it.
fn run_until_it_gives_up(
    sessions: Vec<crate::workspace::Workspace>,
    previously_saved: &str,
    inject_panics: impl FnOnce(&mut HeadlessServer),
) -> GaveUp {
    let _guard = default_session_env_guard();
    let config_home = std::env::temp_dir().join(format!(
        "gmux-panic-save-{}-{}",
        std::process::id(),
        TEST_SERVER_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let previous_config_home = std::env::var_os("XDG_CONFIG_HOME");
    std::env::set_var("XDG_CONFIG_HOME", &config_home);
    let session_path = crate::session::data_dir().join("session.json");
    fs::create_dir_all(crate::session::data_dir()).unwrap();
    fs::write(&session_path, previously_saved).unwrap();
    let mut server = test_headless_server();
    server.app.state.active_session = (!sessions.is_empty()).then_some(0);
    server.app.state.sessions = sessions;
    server.app.no_session = false;
    inject_panics(&mut server);

    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(server.run_loop());

    let session_file = fs::read_to_string(&session_path).unwrap();
    let backups = fs::read_dir(session_path.with_file_name("session-backups"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    match previous_config_home {
        Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
        None => std::env::remove_var("XDG_CONFIG_HOME"),
    }
    let _ = fs::remove_dir_all(&config_home);
    assert!(!server.client_socket_path.exists());
    GaveUp {
        result,
        session_file,
        backups,
    }
}

#[test]
fn main_loop_saves_the_session_and_stops_when_panics_do_not_end() {
    let gave_up = run_until_it_gives_up(vec![test_workspace("work")], "old", |server| {
        server.injected_panics.events = u32::MAX;
    });

    assert!(gave_up.result.is_err());
    assert!(gave_up.session_file.contains("work"));
    assert!(gave_up.backups.iter().any(|backup| backup == "old"));
}

#[test]
fn a_later_panic_keeps_the_session_saved_since_the_last_one() {
    let gave_up = run_until_it_gives_up(vec![test_workspace("work")], "old", |server| {
        let mut history = PanicHistory::default();
        let mut panic_once = |server: &mut HeadlessServer| {
            server
                .recover_from_panic(&mut history, PanicPhase::Events)
                .unwrap();
        };
        let session_path = crate::session::data_dir().join("session.json");
        // Like a real save, this leaves a hard-linked backup alone.
        let save = |content: &str| {
            fs::remove_file(&session_path).unwrap();
            fs::write(&session_path, content).unwrap();
        };
        panic_once(server);
        save("damaged");
        panic_once(server);
        server.recovering_until = Some(Instant::now());
        save("newer");
        // Backups are named by the millisecond.
        std::thread::sleep(Duration::from_millis(2));
        server.injected_panics.events = u32::MAX;
    });

    let mut backups = gave_up.backups;
    backups.retain(|backup| ["old", "damaged", "newer"].contains(&backup.as_str()));
    backups.sort();
    backups.dedup();
    assert_eq!(backups, ["newer", "old"]);
}

#[test]
fn giving_up_without_a_session_keeps_the_saved_one() {
    let gave_up = run_until_it_gives_up(Vec::new(), "old", |server| {
        server.injected_panics.events = u32::MAX;
    });

    assert!(gave_up.result.is_err());
    assert_eq!(gave_up.session_file, "old");
}

#[test]
fn a_client_watching_failing_frames_does_not_replace_the_saved_session() {
    let gave_up = run_until_it_gives_up(Vec::new(), "old", |server| {
        server.injected_panics.events = 1;
        server.injected_panics.renders = u32::MAX;
        queue_ping_requests(server, 3);
        let (writer, _control, _render) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(writer),
            ),
        );
    });

    assert!(gave_up.result.is_err());
    assert_eq!(gave_up.session_file, "old");
    assert!(gave_up.backups.iter().any(|backup| backup == "old"));
}

fn queue_ping_requests(server: &mut HeadlessServer, count: usize) {
    let (api_tx, api_rx) = mpsc::unbounded_channel();
    for i in 0..count {
        let (respond_to, _) = std::sync::mpsc::channel();
        api_tx
            .send(api::ApiRequestMessage {
                request: api::schema::Request {
                    id: format!("flood_{i}"),
                    method: api::schema::Method::Ping(api::schema::PingParams::default()),
                },
                respond_to,
                response_written: None,
            })
            .unwrap();
    }
    server.app.api_rx = api_rx;
}

fn queue_priority_input(server: &HeadlessServer) {
    server
        .server_input_tx
        .send(ServerEvent::ClientInput {
            client_id: 1,
            data: b"x".to_vec(),
            received_at: Instant::now(),
        })
        .unwrap();
}

#[test]
fn api_drain_leaves_a_flood_for_later_ticks() {
    let mut server = test_headless_server();
    let queued = EXTERNAL_EVENT_DRAIN_LIMIT * 3;
    queue_ping_requests(&mut server, queued);

    server.drain_api_requests_with_shutdown_check();

    assert!(server.app.api_rx.len() >= queued - EXTERNAL_EVENT_DRAIN_LIMIT);
    assert!(server.app.api_rx.len() < queued);
}

#[test]
fn api_drain_yields_to_waiting_input_after_one_request() {
    let mut server = test_headless_server();
    queue_ping_requests(&mut server, 10);
    queue_priority_input(&server);

    server.drain_api_requests_with_shutdown_check();

    assert_eq!(server.app.api_rx.len(), 9);
}

#[test]
fn api_drain_answers_everything_during_shutdown() {
    let mut server = test_headless_server();
    queue_ping_requests(&mut server, EXTERNAL_EVENT_DRAIN_LIMIT * 3);
    queue_priority_input(&server);
    server.shutting_down = true;

    server.drain_api_requests_with_shutdown_check();

    assert!(server.app.api_rx.is_empty());
}

#[test]
fn input_that_overtakes_its_connect_event_still_reaches_the_client() {
    let mut server = test_headless_server();
    let (writer, _control_rx, _render_rx) = test_client_writer();
    server
        .server_event_tx
        .try_send(ServerEvent::ClientConnected {
            client_id: 1,
            cols: 80,
            rows: 24,
            cell_width_px: 8,
            cell_height_px: 16,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: None,
            direct_attach_requested: false,
            options: Default::default(),
            writer,
        })
        .unwrap();
    queue_priority_input(&server);

    server.drain_priority_input_events();

    assert!(server.clients[&1].debug_timing.is_some());
}

#[tokio::test]
async fn an_image_that_overtakes_a_direct_attach_reaches_its_terminal() {
    let mut server = test_headless_server();

    let terminal_id = crate::terminal::TerminalId::alloc();
    let (runtime, mut attached_rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
    server
        .app
        .terminal_runtimes
        .insert(terminal_id.clone(), runtime);
    server.app.state.terminals.insert(
        terminal_id.clone(),
        crate::terminal::TerminalState::new(terminal_id.clone(), "/tmp".into()),
    );
    show_terminal_in_a_session(&mut server, &terminal_id);
    server.app.state.active_session = Some(0);
    server.app.state.mode = crate::app::Mode::Terminal;
    let (writer, _control_rx, _render_rx) = test_client_writer();
    for event in [
        ServerEvent::ClientConnected {
            client_id: 1,
            cols: 80,
            rows: 24,
            cell_width_px: 8,
            cell_height_px: 16,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: None,
            direct_attach_requested: true,
            options: Default::default(),
            writer,
        },
        ServerEvent::ClientAttachTerminal {
            client_id: 1,
            terminal_id: terminal_id.to_string(),
            takeover: false,
        },
    ] {
        server.server_event_tx.try_send(event).unwrap();
    }

    server.handle_server_event(ServerEvent::ClientClipboardImage {
        client_id: 1,
        extension: "png".into(),
        data: b"image".to_vec(),
    });

    assert!(server.server_event_rx.is_empty());
    assert!(matches!(
        server.clients[&1].mode,
        ClientConnectionMode::TerminalAttach { .. }
    ));
    let pasted = attached_rx.try_recv().expect("pasted path");
    assert!(String::from_utf8_lossy(&pasted).contains(".png"));
    assert_eq!(server.foreground_client_id, None);
}

#[test]
fn server_event_drain_yields_to_waiting_input_after_one_event() {
    let mut server = test_headless_server();
    for client_id in 100..110 {
        server
            .server_event_tx
            .try_send(ServerEvent::ClientDisconnected { client_id })
            .unwrap();
    }
    queue_priority_input(&server);

    server.drain_server_events();

    assert_eq!(server.server_event_rx.len(), 9);
}

#[test]
fn headless_api_request_drains_all_pending_internal_events_before_reading_state() {
    let mut server = test_headless_server();
    for i in 0..=crate::app::APP_EVENT_DRAIN_LIMIT {
        server
            .app
            .event_tx
            .try_send(AppEvent::ClipboardWrite {
                content: vec![i as u8],
            })
            .unwrap();
    }

    let (respond_to, response_rx) = std::sync::mpsc::channel();
    assert!(
        server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
            request: api::schema::Request {
                id: "headless_stop_after_events".into(),
                method: api::schema::Method::ServerStop(api::schema::EmptyParams::default()),
            },
            respond_to,
            response_written: None,
        })
    );
    let response = response_rx
        .recv_timeout(Duration::from_millis(100))
        .unwrap();
    let response: serde_json::Value = serde_json::from_str(&response).unwrap();

    assert_eq!(response["result"]["type"], "ok");
    assert!(server.app.event_rx.try_recv().is_err());
}

pub(super) fn test_client_writer() -> (ClientWriter, ControlReceiver, RenderReceiver) {
    split_channel()
}

/// Puts `terminal_id` in the only pane of a new session.
fn show_terminal_in_a_session(
    server: &mut HeadlessServer,
    terminal_id: &crate::terminal::TerminalId,
) -> crate::layout::PaneId {
    let mut workspace = test_workspace("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    workspace.tabs[0]
        .panes
        .get_mut(&pane_id)
        .expect("pane")
        .attached_terminal_id = terminal_id.clone();
    server.app.state.sessions = vec![workspace];
    pane_id
}

pub(super) fn retained_test_server(
    initial_screen: &[u8],
) -> (HeadlessServer, RenderReceiver, crate::layout::PaneId) {
    retained_test_server_with_size(initial_screen, (80, 24))
}

fn retained_test_server_with_size(
    initial_screen: &[u8],
    size: (u16, u16),
) -> (HeadlessServer, RenderReceiver, crate::layout::PaneId) {
    let mut server = test_headless_server();
    let mut workspace = test_workspace("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    workspace.insert_test_runtime(
        pane_id,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(size.0, size.1, initial_screen),
    );
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (client_tx, _client_control_rx, client_rx) = test_client_writer();
    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.clients.get_mut(&1).unwrap().terminal_size = size;
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();

    (server, client_rx, pane_id)
}

fn interaction_test_server_with_size(
    initial_screen: &[u8],
    size: (u16, u16),
) -> (
    HeadlessServer,
    RenderReceiver,
    crate::layout::PaneId,
    mpsc::Receiver<Bytes>,
) {
    interaction_test_server_with_size_and_encoding(
        initial_screen,
        size,
        RenderEncoding::SemanticFrame,
    )
}

fn interaction_test_server_with_size_and_encoding(
    initial_screen: &[u8],
    size: (u16, u16),
    render_encoding: RenderEncoding,
) -> (
    HeadlessServer,
    RenderReceiver,
    crate::layout::PaneId,
    mpsc::Receiver<Bytes>,
) {
    let mut server = test_headless_server();
    let mut workspace = test_workspace("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    let (runtime, pane_input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            size.0,
            size.1,
            1_000_000,
            initial_screen,
            1024,
        );
    workspace.insert_test_runtime(pane_id, runtime);
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (client_tx, _client_control_rx, client_rx) = test_client_writer();
    server.clients.insert(
        1,
        ClientConnection::new(
            size,
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            render_encoding,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.clients.get_mut(&1).unwrap().terminal_size = size;
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();

    (server, client_rx, pane_id, pane_input_rx)
}

fn complex_cursor_bench_screen(cols: u16, rows: u16) -> Vec<u8> {
    let mut frame = String::with_capacity(usize::from(cols) * usize::from(rows) * 18);
    frame.push_str("\x1b[H\x1b[2J");
    for y in 0..rows {
        for x in 0..cols {
            let fg = 16 + ((usize::from(x) * 5 + usize::from(y) * 7) % 216);
            let bg = 16 + ((usize::from(x) * 11 + usize::from(y) * 3) % 216);
            let style = match (usize::from(x) + usize::from(y)) % 7 {
                0 => "1",
                1 => "3",
                2 => "4",
                3 => "7",
                4 => "9",
                5 => "1;4",
                _ => "0",
            };
            let ch = b'a' + ((usize::from(x) + usize::from(y) * 3) % 26) as u8;
            frame.push_str(&format!("\x1b[{style};38;5;{fg};48;5;{bg}m{}", ch as char));
        }
        if y + 1 < rows {
            frame.push_str("\x1b[0m\r\n");
        }
    }
    frame.push_str("\x1b[0m\x1b[H");
    frame.into_bytes()
}

struct CursorMotionBenchStats {
    total_loop_us: Vec<u64>,
    handle_event_us: Vec<u64>,
    pty_write_us: Vec<u64>,
    focused_render_us: Vec<u64>,
    recv_frame_us: Vec<u64>,
    server_input_queue_us: Vec<u64>,
    server_input_to_frame_us: Vec<u64>,
    server_dirty_to_frame_us: Vec<u64>,
    server_prepare_us: Vec<u64>,
    encoded_bytes: Vec<u64>,
    full_frames: usize,
    checksum: usize,
}

impl CursorMotionBenchStats {
    fn with_capacity(frames: usize) -> Self {
        Self {
            total_loop_us: Vec::with_capacity(frames),
            handle_event_us: Vec::with_capacity(frames),
            pty_write_us: Vec::with_capacity(frames),
            focused_render_us: Vec::with_capacity(frames),
            recv_frame_us: Vec::with_capacity(frames),
            server_input_queue_us: Vec::with_capacity(frames),
            server_input_to_frame_us: Vec::with_capacity(frames),
            server_dirty_to_frame_us: Vec::with_capacity(frames),
            server_prepare_us: Vec::with_capacity(frames),
            encoded_bytes: Vec::with_capacity(frames),
            full_frames: 0,
            checksum: 0,
        }
    }
}

fn recv_bench_render_message_within(
    rx: &RenderReceiver,
    timeout: Duration,
    label: &str,
) -> (Option<FrameDebugTiming>, usize, bool) {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for {label}");
        let remaining = deadline.saturating_duration_since(now);
        match read_server_message(rx.recv_timeout(remaining).expect(label)) {
            ServerMessage::Frame(frame) => {
                return (frame.debug_timing, frame.rows.len(), true);
            }
            ServerMessage::Terminal(frame) => {
                return (frame.debug_timing, frame.bytes.len(), frame.full);
            }
            _ => continue,
        }
    }
}

fn run_cursor_motion_bench_case(
    label: &str,
    render_encoding: RenderEncoding,
    cols: u16,
    rows: u16,
    frames: usize,
) -> CursorMotionBenchStats {
    let initial_screen = complex_cursor_bench_screen(cols, rows);
    let (mut server, client_rx, pane_id, mut pane_input_rx) =
        interaction_test_server_with_size_and_encoding(
            &initial_screen,
            (cols, rows),
            render_encoding,
        );

    server.render_and_stream();
    let _ = recv_bench_render_message_within(
        &client_rx,
        Duration::from_secs(1),
        "initial cursor-motion benchmark frame",
    );

    let pane_rect = server
        .app
        .state
        .view
        .pane_infos
        .first()
        .expect("cursor-motion benchmark pane geometry")
        .inner_rect;
    let cursor_cols = pane_rect.width.max(1);
    let cursor_rows = pane_rect.height.max(1);

    let mut stats = CursorMotionBenchStats::with_capacity(frames);
    for frame_index in 0..frames {
        let loop_started = Instant::now();
        let handle_started = Instant::now();
        let _ = server.handle_server_event(test_client_input(1, b"\x1b[C"));
        stats
            .handle_event_us
            .push(debug_duration_us(handle_started.elapsed()));

        let _ = pane_input_rx
            .try_recv()
            .expect("pane should receive cursor-motion input");
        let cursor_index = frame_index as u16 + 1;
        let x = (cursor_index % cursor_cols) + 1;
        let y = ((cursor_index / cursor_cols) % cursor_rows) + 1;
        let cursor_move = format!("\x1b[{y};{x}H");
        let pty_started = Instant::now();
        server
            .app
            .state
            .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime")
            .test_process_pty_bytes(cursor_move.as_bytes());
        stats
            .pty_write_us
            .push(debug_duration_us(pty_started.elapsed()));
        server.record_debug_pty_dirty_for_pending_inputs(Instant::now());

        let render_started = Instant::now();
        assert!(
            matches!(
                server.render_focused_latency_update_and_stream(Instant::now()),
                FocusedRender::Done
            ),
            "{label} frame {frame_index} should use focused latency path"
        );
        stats
            .focused_render_us
            .push(debug_duration_us(render_started.elapsed()));

        let recv_started = Instant::now();
        let frame_label = format!("{label} cursor-motion benchmark frame {frame_index}");
        let (timing, encoded_bytes, full) =
            recv_bench_render_message_within(&client_rx, Duration::from_secs(1), &frame_label);
        stats
            .recv_frame_us
            .push(debug_duration_us(recv_started.elapsed()));
        stats
            .total_loop_us
            .push(debug_duration_us(loop_started.elapsed()));
        stats.encoded_bytes.push(encoded_bytes as u64);
        if full {
            stats.full_frames += 1;
        }
        if let Some(timing) = timing {
            stats
                .server_input_queue_us
                .push(timing.server_input_queue_us);
            stats
                .server_input_to_frame_us
                .push(timing.server_input_to_frame_us);
            if let Some(value) = timing.server_pty_dirty_to_frame_us {
                stats.server_dirty_to_frame_us.push(value);
            }
            if let Some(value) = timing.server_prepare_us {
                stats.server_prepare_us.push(value);
            }
        }
        stats.checksum ^= encoded_bytes;
    }

    stats
}

fn print_cursor_motion_bench_stats(label: &str, stats: &CursorMotionBenchStats) {
    println!("{label}:");
    print_latency_bench_stats("  total_loop", &stats.total_loop_us);
    print_latency_bench_stats("  handle_event", &stats.handle_event_us);
    print_latency_bench_stats("  pty_write", &stats.pty_write_us);
    print_latency_bench_stats("  focused_render", &stats.focused_render_us);
    print_latency_bench_stats("  recv_frame", &stats.recv_frame_us);
    print_latency_bench_stats("  server_input_queue", &stats.server_input_queue_us);
    print_latency_bench_stats("  server_input_to_frame", &stats.server_input_to_frame_us);
    print_latency_bench_stats(
        "  server_pty_dirty_to_frame",
        &stats.server_dirty_to_frame_us,
    );
    print_latency_bench_stats("  server_prepare", &stats.server_prepare_us);
    print_latency_bench_stats("  encoded_bytes", &stats.encoded_bytes);
    println!("  full_frames={}", stats.full_frames);
    std::hint::black_box(stats.checksum);
}

fn bench_env_u16(name: &str, default: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn bench_env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn bench_sorted(values: &[u64]) -> Vec<u64> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted
}

fn bench_average(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.iter().sum::<u64>() / values.len() as u64
}

fn bench_percentile(sorted_values: &[u64], percentile: usize) -> u64 {
    if sorted_values.is_empty() {
        return 0;
    }
    let index = ((sorted_values.len() - 1) * percentile) / 100;
    sorted_values[index]
}

fn print_latency_bench_stats(label: &str, values: &[u64]) {
    let sorted = bench_sorted(values);
    println!(
        "{label}: avg={}us p50={}us p95={}us max={}us",
        bench_average(values),
        bench_percentile(&sorted, 50),
        bench_percentile(&sorted, 95),
        sorted.last().copied().unwrap_or_default()
    );
}

fn scrollback_bench_screen(lines: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    for line in 0..lines {
        bytes.extend_from_slice(format!("scroll bench line {line:05}\r\n").as_bytes());
    }
    bytes
}

fn complex_scrollback_bench_screen(cols: u16, lines: usize) -> Vec<u8> {
    let width = usize::from(cols.max(1));
    let mut bytes = Vec::with_capacity(lines.saturating_mul(width).saturating_mul(18));
    for line in 0..lines {
        bytes.extend_from_slice(b"\x1b[0m");
        for col in 0..width {
            if col % 4 == 0 {
                let fg = 16 + ((col * 5 + line * 7) % 216);
                let bg = 16 + ((col * 11 + line * 3) % 216);
                let style = match (col / 4 + line) % 6 {
                    0 => "1",
                    1 => "3",
                    2 => "4",
                    3 => "7",
                    4 => "1;4",
                    _ => "0",
                };
                bytes.extend_from_slice(format!("\x1b[{style};38;5;{fg};48;5;{bg}m").as_bytes());
            }
            let ch = b'a' + ((col + line * 13) % 26) as u8;
            bytes.push(ch);
        }
        bytes.extend_from_slice(b"\x1b[0m\r\n");
    }
    bytes
}

fn scrollback_bench_input(cols: u16, history_lines: usize) -> Vec<u8> {
    if let Ok(path) = std::env::var("GMUX_COPY_SCROLL_BENCH_LOG_PATH") {
        return read_scrollback_bench_log_tail(&path);
    }
    complex_scrollback_bench_screen(cols, history_lines)
}

fn read_scrollback_bench_log_tail(path: &str) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};

    let max_bytes = bench_env_usize("GMUX_COPY_SCROLL_BENCH_LOG_BYTES", 64 * 1024 * 1024);
    let mut file = fs::File::open(path).expect("copy scrollback benchmark log file");
    let file_len = file
        .metadata()
        .expect("copy scrollback benchmark log metadata")
        .len();
    let read_len = file_len.min(max_bytes as u64);
    file.seek(SeekFrom::End(-(read_len as i64)))
        .expect("seek copy scrollback benchmark log tail");
    let mut bytes = Vec::with_capacity(read_len as usize);
    file.read_to_end(&mut bytes)
        .expect("read copy scrollback benchmark log tail");

    let start = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(0, |index| index.saturating_add(1));
    let bytes = bytes.split_off(start);
    let mut normalized = Vec::with_capacity(bytes.len().saturating_add(bytes.len() / 16));
    for byte in bytes {
        if byte == b'\n' && !normalized.ends_with(b"\r") {
            normalized.push(b'\r');
        }
        normalized.push(byte);
    }
    if !normalized.ends_with(b"\n") {
        normalized.extend_from_slice(b"\r\n");
    }
    normalized
}

struct CopyModeScrollbackBenchStats {
    total_loop_us: Vec<u64>,
    handle_event_us: Vec<u64>,
    pty_append_us: Vec<u64>,
    render_and_stream_us: Vec<u64>,
    recv_frame_us: Vec<u64>,
    input_queue_us: Vec<u64>,
    input_to_frame_us: Vec<u64>,
    render_us: Vec<u64>,
    frame_build_us: Vec<u64>,
    prepare_us: Vec<u64>,
    compute_view_us: Vec<u64>,
    terminal_new_us: Vec<u64>,
    draw_us: Vec<u64>,
    buffer_clone_us: Vec<u64>,
    cursor_us: Vec<u64>,
    encoded_bytes: Vec<u64>,
    checksum: usize,
}

impl CopyModeScrollbackBenchStats {
    fn with_capacity(frames: usize) -> Self {
        Self {
            total_loop_us: Vec::with_capacity(frames),
            handle_event_us: Vec::with_capacity(frames),
            pty_append_us: Vec::with_capacity(frames),
            render_and_stream_us: Vec::with_capacity(frames),
            recv_frame_us: Vec::with_capacity(frames),
            input_queue_us: Vec::with_capacity(frames),
            input_to_frame_us: Vec::with_capacity(frames),
            render_us: Vec::with_capacity(frames),
            frame_build_us: Vec::with_capacity(frames),
            prepare_us: Vec::with_capacity(frames),
            compute_view_us: Vec::with_capacity(frames),
            terminal_new_us: Vec::with_capacity(frames),
            draw_us: Vec::with_capacity(frames),
            buffer_clone_us: Vec::with_capacity(frames),
            cursor_us: Vec::with_capacity(frames),
            encoded_bytes: Vec::with_capacity(frames),
            checksum: 0,
        }
    }

    fn push_render_breakdown(
        &mut self,
        breakdown: crate::server::render_stream::BenchRenderBreakdown,
    ) {
        self.compute_view_us.push(breakdown.compute_view_us);
        self.terminal_new_us.push(breakdown.terminal_new_us);
        self.draw_us.push(breakdown.draw_us);
        self.buffer_clone_us.push(breakdown.buffer_clone_us);
        self.cursor_us.push(breakdown.cursor_us);
    }
}

fn render_copy_mode_bench_frame(
    server: &mut HeadlessServer,
    client_id: u64,
) -> crate::server::render_stream::BenchRenderBreakdown {
    let (cols, rows) = server.effective_size;
    let area = Rect::new(0, 0, cols, rows);
    let cell_size = server
        .clients
        .get(&client_id)
        .map(|client| client.cell_size)
        .unwrap_or_default();
    let render_cell_size = if server.app.state.kitty_graphics_enabled && cell_size.is_known() {
        cell_size
    } else {
        crate::kitty_graphics::HostCellSize::default()
    };

    let debug_render_started = Instant::now();
    let (buffer, cursor, breakdown) =
        crate::server::render_stream::render_virtual_with_runtime_registry_bench_breakdown(
            &mut server.app.state,
            &server.app.terminal_runtimes,
            area,
            true,
            render_cell_size,
        );
    let render_duration = debug_render_started.elapsed();

    let debug_frame_build_started = Instant::now();
    let details = crate::server::render_stream::take_drawn_details(
        &server.app.state,
        &server.app.terminal_runtimes,
    );
    let frame = FrameData::from_ratatui_buffer_with_hyperlinks_and_decorations(
        &buffer,
        cursor,
        &details.hyperlinks,
        &details.decorations,
    );
    let snapshot = server.store_app_frame_snapshot(
        frame,
        ServerRenderDebug {
            render_us: Some(debug_duration_us(render_duration)),
            frame_build_us: Some(debug_duration_us(debug_frame_build_started.elapsed())),
        },
    );

    let mut broken_clients = Vec::new();
    server.stream_frame_to_client(
        client_id,
        snapshot.frame.clone(),
        (cols, rows),
        cell_size,
        Some(client_id) == server.foreground_client_id,
        ServerFrameDebugContext {
            render: ServerRenderDebug {
                render_us: Some(debug_duration_us(render_duration)),
                frame_build_us: Some(debug_duration_us(debug_frame_build_started.elapsed())),
            },
            target_count: 1,
        },
        &mut broken_clients,
    );
    assert!(
        broken_clients.is_empty(),
        "copy-mode benchmark client disconnected"
    );
    server.compute_foreground_view_geometry();
    server.app.full_redraw_pending = false;
    breakdown
}

fn run_complex_copy_mode_scrollback_bench_case(
    label: &str,
    input_for_frame: impl Fn(usize) -> Vec<u8>,
    cursor_row: u16,
    cols: u16,
    rows: u16,
    frames: usize,
    history_lines: usize,
    scrollback_limit_bytes: usize,
    initial_offset_from_bottom: usize,
    live_append: bool,
) -> CopyModeScrollbackBenchStats {
    let initial_screen = scrollback_bench_input(cols, history_lines);
    let append_source = initial_screen.clone();
    let mut server = test_headless_server();
    let mut workspace = test_workspace("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    let (runtime, _pane_input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            cols,
            rows,
            scrollback_limit_bytes,
            &initial_screen,
            1024,
        );
    runtime.set_scroll_offset_from_bottom(initial_offset_from_bottom);
    workspace.insert_test_runtime(pane_id, runtime);
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (client_tx, _client_control_rx, client_rx) = test_client_writer();
    server.clients.insert(
        1,
        ClientConnection::new(
            (cols, rows),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.clients.get_mut(&1).unwrap().terminal_size = (cols, rows);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();

    server.render_and_stream();
    let _ = recv_server_frame_within(
        &client_rx,
        Duration::from_secs(1),
        "terminal-mode complex scrollback geometry frame",
    );

    server
        .app
        .state
        .enter_copy_mode(&server.app.terminal_runtimes);
    let pane_rect = server
        .app
        .state
        .view
        .pane_infos
        .first()
        .map(|info| info.inner_rect)
        .unwrap_or_else(|| Rect::new(0, 0, cols, rows));
    if let Some(copy_mode) = server.app.state.copy_mode.as_mut() {
        copy_mode.cursor_row = cursor_row.min(pane_rect.height.saturating_sub(1));
        copy_mode.cursor_col = pane_rect.width.saturating_sub(1) / 2;
    }

    let _ = render_copy_mode_bench_frame(&mut server, 1);
    let _ = recv_server_frame_within(
        &client_rx,
        Duration::from_secs(1),
        "initial complex copy-mode scrollback benchmark frame",
    );

    let mut stats = CopyModeScrollbackBenchStats::with_capacity(frames);
    for frame_index in 0..frames {
        let loop_started = Instant::now();
        let input = input_for_frame(frame_index);
        let handle_started = Instant::now();
        assert!(
            server.handle_server_event(test_client_input(1, input)),
            "{label} frame {frame_index} should change copy-mode state"
        );
        stats
            .handle_event_us
            .push(debug_duration_us(handle_started.elapsed()));

        if live_append {
            let append_started = Instant::now();
            let append_bytes = bench_env_usize("GMUX_COPY_SCROLL_BENCH_APPEND_BYTES", 16 * 1024);
            let chunk = copy_mode_bench_append_chunk(&append_source, frame_index, append_bytes);
            server
                .app
                .state
                .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
                .expect("runtime")
                .test_process_pty_bytes(&chunk);
            server.record_debug_pty_dirty_for_pending_inputs(Instant::now());
            stats
                .pty_append_us
                .push(debug_duration_us(append_started.elapsed()));
        }

        let render_started = Instant::now();
        let breakdown = render_copy_mode_bench_frame(&mut server, 1);
        stats
            .render_and_stream_us
            .push(debug_duration_us(render_started.elapsed()));
        stats.push_render_breakdown(breakdown);

        let recv_started = Instant::now();
        let frame_label = format!("{label} complex copy-mode scrollback frame {frame_index}");
        let frame = recv_server_frame_within(&client_rx, Duration::from_secs(1), &frame_label);
        stats
            .recv_frame_us
            .push(debug_duration_us(recv_started.elapsed()));
        stats
            .total_loop_us
            .push(debug_duration_us(loop_started.elapsed()));

        let timing = frame
            .debug_timing
            .expect("copy-mode scrollback benchmark frame should include debug timing");
        stats.input_queue_us.push(timing.server_input_queue_us);
        stats
            .input_to_frame_us
            .push(timing.server_input_to_frame_us);
        if let Some(value) = timing.server_render_us {
            stats.render_us.push(value);
        }
        if let Some(value) = timing.server_frame_build_us {
            stats.frame_build_us.push(value);
        }
        if let Some(value) = timing.server_prepare_us {
            stats.prepare_us.push(value);
        }
        stats.encoded_bytes.push(frame.cells().count() as u64);
        stats.checksum ^= frame.cells().count();
    }
    stats
}

fn copy_mode_bench_append_chunk(source: &[u8], frame_index: usize, bytes: usize) -> Vec<u8> {
    if source.is_empty() || bytes == 0 {
        return b"live tail benchmark line\r\n".to_vec();
    }
    let start = frame_index.saturating_mul(bytes) % source.len();
    let first_len = bytes.min(source.len().saturating_sub(start));
    let mut chunk = Vec::with_capacity(bytes.saturating_add(2));
    chunk.extend_from_slice(&source[start..start + first_len]);
    if first_len < bytes {
        chunk.extend_from_slice(&source[..(bytes - first_len).min(source.len())]);
    }
    if !chunk.ends_with(b"\n") {
        chunk.extend_from_slice(b"\r\n");
    }
    chunk
}

fn print_copy_mode_scrollback_bench_stats(label: &str, stats: &CopyModeScrollbackBenchStats) {
    println!("{label}:");
    print_latency_bench_stats("  total_loop", &stats.total_loop_us);
    print_latency_bench_stats("  handle_event", &stats.handle_event_us);
    print_latency_bench_stats("  pty_append", &stats.pty_append_us);
    print_latency_bench_stats("  render_and_stream", &stats.render_and_stream_us);
    print_latency_bench_stats("  recv_frame", &stats.recv_frame_us);
    print_latency_bench_stats("  server_input_queue", &stats.input_queue_us);
    print_latency_bench_stats("  server_input_to_frame", &stats.input_to_frame_us);
    print_latency_bench_stats("  server_render", &stats.render_us);
    print_latency_bench_stats("  server_frame_build", &stats.frame_build_us);
    print_latency_bench_stats("  server_prepare", &stats.prepare_us);
    print_latency_bench_stats("  render.compute_view", &stats.compute_view_us);
    print_latency_bench_stats("  render.terminal_new", &stats.terminal_new_us);
    print_latency_bench_stats("  render.draw", &stats.draw_us);
    print_latency_bench_stats("  render.buffer_clone", &stats.buffer_clone_us);
    print_latency_bench_stats("  render.cursor", &stats.cursor_us);
    print_latency_bench_stats("  encoded_cells", &stats.encoded_bytes);
    std::hint::black_box(stats.checksum);
}

struct HostScrollBenchStats {
    total_loop_us: Vec<u64>,
    handle_event_us: Vec<u64>,
    render_and_stream_us: Vec<u64>,
    recv_frame_us: Vec<u64>,
    input_to_frame_us: Vec<u64>,
    render_us: Vec<u64>,
    frame_build_us: Vec<u64>,
    prepare_us: Vec<u64>,
    checksum: usize,
}

impl HostScrollBenchStats {
    fn with_capacity(frames: usize) -> Self {
        Self {
            total_loop_us: Vec::with_capacity(frames),
            handle_event_us: Vec::with_capacity(frames),
            render_and_stream_us: Vec::with_capacity(frames),
            recv_frame_us: Vec::with_capacity(frames),
            input_to_frame_us: Vec::with_capacity(frames),
            render_us: Vec::with_capacity(frames),
            frame_build_us: Vec::with_capacity(frames),
            prepare_us: Vec::with_capacity(frames),
            checksum: 0,
        }
    }
}

fn run_host_scrollback_input_bench_case(
    label: &str,
    input_for_pane: impl FnOnce(Rect) -> Vec<u8>,
    cols: u16,
    rows: u16,
    frames: usize,
    history_lines: usize,
    scrollback_limit_bytes: usize,
    initial_offset_from_bottom: usize,
) -> HostScrollBenchStats {
    let initial_screen = scrollback_bench_screen(history_lines);
    let mut server = test_headless_server();
    let mut workspace = test_workspace("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    let (runtime, _pane_input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            cols,
            rows,
            scrollback_limit_bytes,
            &initial_screen,
            1024,
        );
    workspace.insert_test_runtime(pane_id, runtime);
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;
    server.app.state.mouse_capture = true;

    let (client_tx, _client_control_rx, client_rx) = test_client_writer();
    server.clients.insert(
        1,
        ClientConnection::new(
            (cols, rows),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.clients.get_mut(&1).unwrap().terminal_size = (cols, rows);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();

    server.render_and_stream();
    let _ = recv_server_frame_within(
        &client_rx,
        Duration::from_secs(1),
        "initial host scroll benchmark frame",
    );
    let pane_rect = server
        .app
        .state
        .view
        .pane_infos
        .first()
        .expect("host scroll benchmark pane geometry")
        .inner_rect;
    let input = input_for_pane(pane_rect);
    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.set_scroll_offset_from_bottom(initial_offset_from_bottom);
    server.render_and_stream();
    let _ = recv_server_frame_within(
        &client_rx,
        Duration::from_secs(1),
        "scrolled host scroll benchmark baseline",
    );

    let mut stats = HostScrollBenchStats::with_capacity(frames);
    for frame_index in 0..frames {
        let loop_started = Instant::now();
        let handle_started = Instant::now();
        assert!(
            server.handle_server_event(test_client_input(1, input.clone())),
            "{label} frame {frame_index} should change host scrollback"
        );
        stats
            .handle_event_us
            .push(debug_duration_us(handle_started.elapsed()));

        let render_started = Instant::now();
        server.render_and_stream();
        stats
            .render_and_stream_us
            .push(debug_duration_us(render_started.elapsed()));

        let recv_started = Instant::now();
        let frame_label = format!("{label} host scroll benchmark frame {frame_index}");
        let frame = recv_server_frame_within(&client_rx, Duration::from_secs(1), &frame_label);
        stats
            .recv_frame_us
            .push(debug_duration_us(recv_started.elapsed()));
        stats
            .total_loop_us
            .push(debug_duration_us(loop_started.elapsed()));

        let timing = frame
            .debug_timing
            .expect("host scroll benchmark frame should include debug timing");
        stats
            .input_to_frame_us
            .push(timing.server_input_to_frame_us);
        if let Some(value) = timing.server_render_us {
            stats.render_us.push(value);
        }
        if let Some(value) = timing.server_frame_build_us {
            stats.frame_build_us.push(value);
        }
        if let Some(value) = timing.server_prepare_us {
            stats.prepare_us.push(value);
        }
        stats.checksum ^= frame.cells().count();
    }
    stats
}

fn print_host_scroll_bench_stats(label: &str, stats: &HostScrollBenchStats) {
    println!("{label}:");
    print_latency_bench_stats("  total_loop", &stats.total_loop_us);
    print_latency_bench_stats("  handle_event", &stats.handle_event_us);
    print_latency_bench_stats("  render_and_stream", &stats.render_and_stream_us);
    print_latency_bench_stats("  recv_frame", &stats.recv_frame_us);
    print_latency_bench_stats("  server_input_to_frame", &stats.input_to_frame_us);
    print_latency_bench_stats("  server_render", &stats.render_us);
    print_latency_bench_stats("  server_frame_build", &stats.frame_build_us);
    print_latency_bench_stats("  server_prepare", &stats.prepare_us);
    std::hint::black_box(stats.checksum);
}

#[tokio::test]
#[ignore = "host scrollback benchmark; run with `cargo test --release --locked host_scrollback_input_latency_benchmark -- --ignored --nocapture`"]
async fn host_scrollback_input_latency_benchmark() {
    let cols = bench_env_u16("GMUX_SCROLL_BENCH_COLS", 160);
    let rows = bench_env_u16("GMUX_SCROLL_BENCH_ROWS", 48);
    let frames = bench_env_usize("GMUX_SCROLL_BENCH_FRAMES", 240);
    let history_lines = bench_env_usize("GMUX_SCROLL_BENCH_HISTORY_LINES", 20_000);
    let scrollback_limit_bytes =
        bench_env_usize("GMUX_SCROLL_BENCH_SCROLLBACK_LIMIT_BYTES", 64 * 1024 * 1024);
    let page_lines = rows.saturating_sub(2).max(1) as usize;
    let initial_offset_from_bottom = frames
        .saturating_mul(page_lines)
        .saturating_add(usize::from(rows) * 4);

    let wheel = run_host_scrollback_input_bench_case(
        "wheel_scroll_down_tick",
        |pane_rect| {
            let mouse_col = pane_rect.x + pane_rect.width.min(2).saturating_sub(1);
            let mouse_row = pane_rect.y + pane_rect.height.min(2).saturating_sub(1);
            format!("\x1b[<65;{};{}M", mouse_col + 1, mouse_row + 1).into_bytes()
        },
        cols,
        rows,
        frames,
        history_lines,
        scrollback_limit_bytes,
        initial_offset_from_bottom,
    );
    let page_down = run_host_scrollback_input_bench_case(
        "pagedown_repeat",
        |_| b"\x1b[6;1:2~".to_vec(),
        cols,
        rows,
        frames,
        history_lines,
        scrollback_limit_bytes,
        initial_offset_from_bottom,
    );

    println!(
            "host_scrollback_input_latency: frames={} cols={} rows={} history_lines={} scrollback_limit_bytes={} initial_offset_from_bottom={}",
            frames, cols, rows, history_lines, scrollback_limit_bytes, initial_offset_from_bottom
        );
    print_host_scroll_bench_stats("wheel_scroll_down_tick", &wheel);
    print_host_scroll_bench_stats("pagedown_repeat", &page_down);
    let wheel_avg = bench_average(&wheel.total_loop_us);
    let page_down_avg = bench_average(&page_down.total_loop_us);
    println!(
        "comparison: wheel_avg={}us pagedown_avg={}us wheel/pagedown={:.2}x",
        wheel_avg,
        page_down_avg,
        if page_down_avg == 0 {
            0.0
        } else {
            wheel_avg as f64 / page_down_avg as f64
        }
    );
}

#[tokio::test]
#[ignore = "complex copy-mode scrollback benchmark; run with `just bench-copy-scrollback-latency`"]
async fn complex_copy_mode_scrollback_latency_benchmark() {
    let cols = bench_env_u16("GMUX_COPY_SCROLL_BENCH_COLS", 160);
    let rows = bench_env_u16("GMUX_COPY_SCROLL_BENCH_ROWS", 48);
    let frames = bench_env_usize("GMUX_COPY_SCROLL_BENCH_FRAMES", 120);
    let history_lines = bench_env_usize("GMUX_COPY_SCROLL_BENCH_HISTORY_LINES", 8_000);
    let scrollback_limit_bytes = bench_env_usize(
        "GMUX_COPY_SCROLL_BENCH_SCROLLBACK_LIMIT_BYTES",
        128 * 1024 * 1024,
    );
    let initial_offset_from_bottom = bench_env_usize(
        "GMUX_COPY_SCROLL_BENCH_INITIAL_OFFSET_FROM_BOTTOM",
        frames.saturating_add(usize::from(rows) * 8),
    );

    let cursor_only = run_complex_copy_mode_scrollback_bench_case(
        "cursor_only_in_viewport",
        |frame_index| {
            if frame_index % 2 == 0 {
                b"k".to_vec()
            } else {
                b"j".to_vec()
            }
        },
        rows / 2,
        cols,
        rows,
        frames,
        history_lines,
        scrollback_limit_bytes,
        initial_offset_from_bottom,
        false,
    );
    let line_scroll = run_complex_copy_mode_scrollback_bench_case(
        "line_scroll_at_top_cursor",
        |_| b"k".to_vec(),
        0,
        cols,
        rows,
        frames,
        history_lines,
        scrollback_limit_bytes,
        initial_offset_from_bottom,
        false,
    );
    let page_scroll = run_complex_copy_mode_scrollback_bench_case(
        "pageup_repeat",
        |_| b"\x1b[5~".to_vec(),
        0,
        cols,
        rows,
        frames,
        history_lines,
        scrollback_limit_bytes,
        initial_offset_from_bottom.saturating_add(frames.saturating_mul(usize::from(rows))),
        false,
    );
    let live_tail_cursor = run_complex_copy_mode_scrollback_bench_case(
        "live_tail_cursor_only_in_viewport",
        |frame_index| {
            if frame_index % 2 == 0 {
                b"k".to_vec()
            } else {
                b"j".to_vec()
            }
        },
        rows / 2,
        cols,
        rows,
        frames,
        history_lines,
        scrollback_limit_bytes,
        initial_offset_from_bottom,
        true,
    );

    println!(
            "complex_copy_mode_scrollback_latency: frames={} cols={} rows={} history_lines={} scrollback_limit_bytes={} initial_offset_from_bottom={}",
            frames,
            cols,
            rows,
            history_lines,
            scrollback_limit_bytes,
            initial_offset_from_bottom,
        );
    print_copy_mode_scrollback_bench_stats("cursor_only_in_viewport", &cursor_only);
    print_copy_mode_scrollback_bench_stats("line_scroll_at_top_cursor", &line_scroll);
    print_copy_mode_scrollback_bench_stats("pageup_repeat", &page_scroll);
    print_copy_mode_scrollback_bench_stats("live_tail_cursor_only_in_viewport", &live_tail_cursor);
}

#[tokio::test]
#[ignore = "interaction benchmark; run with `just bench-input-latency`"]
async fn held_key_interaction_latency_benchmark() {
    let cols = bench_env_u16("GMUX_INTERACTION_BENCH_COLS", 160);
    let rows = bench_env_u16("GMUX_INTERACTION_BENCH_ROWS", 48);
    let frames = bench_env_usize("GMUX_INTERACTION_BENCH_FRAMES", 240);
    let initial_screen = b"gmux interaction latency benchmark\r\n$ ";
    let (mut server, client_rx, pane_id, mut pane_input_rx) =
        interaction_test_server_with_size(initial_screen, (cols, rows));

    server.render_and_stream();
    let _ = recv_server_frame_within(
        &client_rx,
        Duration::from_secs(1),
        "initial interaction benchmark frame",
    );

    let mut total_loop_us = Vec::with_capacity(frames);
    let mut input_queue_us = Vec::with_capacity(frames);
    let mut input_to_frame_us = Vec::with_capacity(frames);
    let mut app_response_us = Vec::with_capacity(frames);
    let mut dirty_to_frame_us = Vec::with_capacity(frames);
    let mut render_us = Vec::with_capacity(frames);
    let mut frame_build_us = Vec::with_capacity(frames);
    let mut prepare_us = Vec::with_capacity(frames);
    let mut checksum = 0usize;

    for _ in 0..frames {
        let loop_started = Instant::now();
        let _ = server.handle_server_event(test_client_input(1, b"a"));
        let echoed = pane_input_rx
            .try_recv()
            .expect("pane should receive held-key input");
        server
            .app
            .state
            .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime")
            .test_process_pty_bytes(&echoed);
        server.record_debug_pty_dirty_for_pending_inputs(Instant::now());
        server.render_and_stream();
        let frame = recv_server_frame_within(
            &client_rx,
            Duration::from_secs(1),
            "held-key interaction benchmark frame",
        );
        let timing = frame
            .debug_timing
            .expect("interaction benchmark frame should include debug timing");
        total_loop_us.push(debug_duration_us(loop_started.elapsed()));
        input_queue_us.push(timing.server_input_queue_us);
        input_to_frame_us.push(timing.server_input_to_frame_us);
        if let Some(value) = timing.server_app_response_us {
            app_response_us.push(value);
        }
        if let Some(value) = timing.server_pty_dirty_to_frame_us {
            dirty_to_frame_us.push(value);
        }
        if let Some(value) = timing.server_render_us {
            render_us.push(value);
        }
        if let Some(value) = timing.server_frame_build_us {
            frame_build_us.push(value);
        }
        if let Some(value) = timing.server_prepare_us {
            prepare_us.push(value);
        }
        checksum ^= frame.cells().count();
    }
    std::hint::black_box(checksum);

    println!(
        "held_key_interaction_latency: frames={} cols={} rows={} input=a",
        frames, cols, rows
    );
    print_latency_bench_stats("total_loop", &total_loop_us);
    print_latency_bench_stats("server_input_queue", &input_queue_us);
    print_latency_bench_stats("server_input_to_frame", &input_to_frame_us);
    print_latency_bench_stats("server_app_response", &app_response_us);
    print_latency_bench_stats("server_pty_dirty_to_frame", &dirty_to_frame_us);
    print_latency_bench_stats("server_render", &render_us);
    print_latency_bench_stats("server_frame_build", &frame_build_us);
    print_latency_bench_stats("server_prepare", &prepare_us);
}

#[tokio::test]
#[ignore = "cursor-motion latency benchmark; run with `just bench-cursor-latency-synthetic`"]
async fn cursor_motion_interaction_latency_benchmark() {
    let cols = bench_env_u16("GMUX_CURSOR_BENCH_COLS", 160);
    let rows = bench_env_u16("GMUX_CURSOR_BENCH_ROWS", 48);
    let frames = bench_env_usize("GMUX_CURSOR_BENCH_FRAMES", 480);

    let semantic = run_cursor_motion_bench_case(
        "semantic_cursor_motion",
        RenderEncoding::SemanticFrame,
        cols,
        rows,
        frames,
    );
    let terminal_ansi = run_cursor_motion_bench_case(
        "terminal_ansi_cursor_motion",
        RenderEncoding::TerminalAnsi,
        cols,
        rows,
        frames,
    );

    println!(
        "cursor_motion_interaction_latency: frames={} cols={} rows={}",
        frames, cols, rows
    );
    print_cursor_motion_bench_stats("semantic_cursor_motion", &semantic);
    print_cursor_motion_bench_stats("terminal_ansi_cursor_motion", &terminal_ansi);
}

fn assert_frame_data_eq(actual: &FrameData, expected: &FrameData) {
    assert_eq!(
        (actual.width, actual.height),
        (expected.width, expected.height)
    );
    assert_eq!(actual.cursor, expected.cursor, "cursor mismatch");
    assert_eq!(actual.hyperlinks, expected.hyperlinks, "hyperlink mismatch");
    assert_eq!(
        actual.cells().count(),
        expected.cells().count(),
        "cell length mismatch"
    );
    for (idx, (actual_cell, expected_cell)) in actual.cells().zip(expected.cells()).enumerate() {
        assert_eq!(
            actual_cell,
            expected_cell,
            "cell mismatch at index {idx} (x={}, y={})",
            idx % usize::from(actual.width),
            idx / usize::from(actual.width),
        );
    }
}

#[test]
fn focused_latency_timer_requests_catch_up_after_quiet_window() {
    let mut server = test_headless_server();
    let workspace = crate::workspace::Workspace::test_new("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    let now = Instant::now();
    server.focused_input_pane_id = Some(pane_id);
    server.focused_input_deadline = Some(now + FOCUSED_INPUT_LATENCY_WINDOW);
    server.note_latency_background_skipped(now);

    assert!(!server.handle_focused_latency_timers(now + Duration::from_millis(49)));
    assert!(server.latency_background_dirty);

    assert!(server.handle_focused_latency_timers(now + Duration::from_millis(50)));
    assert_eq!(server.focused_input_pane_id, None);
    assert_eq!(server.focused_input_deadline, None);
    assert_eq!(server.latency_background_render_at, None);
    assert!(!server.latency_background_dirty);
}

#[test]
fn focused_latency_timer_defers_background_catch_up_while_input_is_active() {
    let mut server = test_headless_server();
    let workspace = crate::workspace::Workspace::test_new("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    let now = Instant::now();
    server.focused_input_pane_id = Some(pane_id);
    server.focused_input_deadline = Some(now + Duration::from_secs(1));
    server.note_latency_background_skipped(now);

    assert!(!server.handle_focused_latency_timers(
        now + LATENCY_BACKGROUND_RENDER_INTERVAL - Duration::from_millis(1)
    ));
    assert!(server.latency_background_dirty);

    assert!(!server.handle_focused_latency_timers(now + LATENCY_BACKGROUND_RENDER_INTERVAL));
    assert!(server.latency_background_dirty);
    assert_eq!(server.latency_background_render_at, None);

    assert!(server.handle_focused_latency_timers(now + Duration::from_secs(1)));
    assert_eq!(server.focused_input_pane_id, None);
    assert_eq!(server.focused_input_deadline, None);
    assert!(!server.latency_background_dirty);
}

#[test]
fn foreground_client_applies_client_keybindings() {
    let mut server = test_headless_server();
    let local_config: crate::config::Config = toml::from_str(
        r#"
[keys]
prefix = "ctrl+a"
new_tab = "prefix+t"
"#,
    )
    .unwrap();
    let local_keybindings = local_config.live_keybinds().unwrap();
    let (writer_a, _control_a, _render_a) = test_client_writer();
    let (writer_b, _control_b, _render_b) = test_client_writer();

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 1,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: Some(Box::new(local_keybindings)),
        direct_attach_requested: false,
        options: Default::default(),
        writer: writer_a,
    }));
    assert_eq!(
        server.app.state.prefix_code,
        crossterm::event::KeyCode::Char('a')
    );
    assert!(server
        .app
        .state
        .keybinds
        .new_tab
        .bindings
        .iter()
        .any(|binding| binding.label == "prefix+t"));

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 2,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: None,
        direct_attach_requested: false,
        options: Default::default(),
        writer: writer_b,
    }));
    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(
        server.app.state.prefix_code,
        crossterm::event::KeyCode::Char('a')
    );

    assert!(server.promote_client_to_foreground(2));
    assert_eq!(
        server.app.state.prefix_code,
        crossterm::event::KeyCode::Char('b')
    );
    assert!(server
        .app
        .state
        .keybinds
        .new_tab
        .bindings
        .iter()
        .any(|binding| binding.label == "prefix+c"));
}

#[test]
fn local_keybinding_client_hides_server_keybinding_warnings() {
    let mut server = test_headless_server();
    let diagnostics = vec![
        "unsafe direct keybinding: keys.close_pane = \"x\" would intercept typing".to_owned(),
        "theme warning".to_owned(),
    ];
    let (full, without_keybindings) = server_config_diagnostic_summaries(&diagnostics);
    server.server_config_diagnostic = full.clone();
    server.server_config_diagnostic_without_keybindings = without_keybindings.clone();
    server.app.state.config_diagnostic = full;
    let local_keybindings = crate::config::Config::default().live_keybinds().unwrap();
    let (writer_a, _control_a, _render_a) = test_client_writer();
    let (writer_b, _control_b, _render_b) = test_client_writer();

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 1,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: Some(Box::new(local_keybindings)),
        direct_attach_requested: false,
        options: Default::default(),
        writer: writer_a,
    }));
    assert_eq!(server.app.state.config_diagnostic, without_keybindings);

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 2,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: None,
        direct_attach_requested: false,
        options: Default::default(),
        writer: writer_b,
    }));
    assert_eq!(server.app.state.config_diagnostic, without_keybindings);
    assert!(server.promote_client_to_foreground(2));
    assert_eq!(
        server.app.state.config_diagnostic,
        server.server_config_diagnostic
    );
}

#[test]
fn local_keybinding_client_keeps_local_keybindings_after_settings_save() {
    let path = std::env::temp_dir().join(format!(
        "gmux-headless-settings-{}-{}.toml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&path, "onboarding = false\n").unwrap();
    let _guard = crate::test_support::env_lock();
    std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, &path);

    let mut server = test_headless_server();
    let local_config: crate::config::Config = toml::from_str(
        r#"
[keys]
prefix = "ctrl+a"
new_tab = "prefix+n"
next_tab = ""
"#,
    )
    .unwrap();
    let local_keybindings = local_config.live_keybinds().unwrap();
    let (writer, _control, _render) = test_client_writer();
    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 1,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: Some(Box::new(local_keybindings)),
        direct_attach_requested: false,
        options: Default::default(),
        writer,
    }));
    server.app.state.mode = crate::app::Mode::Settings;
    server.app.state.settings.page = crate::app::state::SettingsPage::ToastDelivery;
    server.app.state.settings.list.selected = 1;

    assert!(server.handle_server_event(test_client_input(1, b"\r".to_vec())));

    assert_eq!(
        server.app.state.prefix_code,
        crossterm::event::KeyCode::Char('a')
    );
    assert!(server
        .app
        .state
        .keybinds
        .new_tab
        .bindings
        .iter()
        .any(|binding| binding.label == "prefix+n"));
    assert!(server.app.state.toast.is_none());
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.contains("delivery = \"gmux\""));

    std::env::remove_var(crate::config::CONFIG_PATH_ENV_VAR);
    let _ = std::fs::remove_file(path);
}

#[test]
fn invalid_server_keybindings_do_not_cache_local_keybindings_after_settings_save() {
    let path = std::env::temp_dir().join(format!(
        "gmux-headless-invalid-settings-{}-{}.toml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(
        &path,
        "onboarding = false\n[keys]\nnew_tab = \"x\"\n[ui.toast]\ndelivery = \"off\"\n",
    )
    .unwrap();
    let _guard = crate::test_support::env_lock();
    std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, &path);

    let mut server = test_headless_server();
    let previous_server_config: crate::config::Config =
        toml::from_str("[keys]\nprefix = \"ctrl+c\"\nnew_tab = \"prefix+m\"\n").unwrap();
    server.server_keybindings = previous_server_config.live_keybinds().unwrap();
    let local_config: crate::config::Config = toml::from_str(
        r#"
[keys]
prefix = "ctrl+a"
new_tab = "prefix+n"
next_tab = ""
"#,
    )
    .unwrap();
    let (writer_a, _control_a, _render_a) = test_client_writer();
    let (writer_b, _control_b, _render_b) = test_client_writer();

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 1,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: Some(Box::new(local_config.live_keybinds().unwrap())),
        direct_attach_requested: false,
        options: Default::default(),
        writer: writer_a,
    }));
    server.app.state.mode = crate::app::Mode::Settings;
    server.app.state.settings.page = crate::app::state::SettingsPage::ToastDelivery;
    server.app.state.settings.list.selected = 1;

    assert!(server.handle_server_event(test_client_input(1, b"\r".to_vec())));

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 2,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: None,
        direct_attach_requested: false,
        options: Default::default(),
        writer: writer_b,
    }));
    assert_eq!(
        server.app.state.prefix_code,
        crossterm::event::KeyCode::Char('a')
    );

    assert!(server.promote_client_to_foreground(2));
    assert_eq!(
        server.app.state.prefix_code,
        crossterm::event::KeyCode::Char('c')
    );
    assert!(server
        .app
        .state
        .keybinds
        .new_tab
        .bindings
        .iter()
        .any(|binding| binding.label == "prefix+m"));

    std::env::remove_var(crate::config::CONFIG_PATH_ENV_VAR);
    let _ = std::fs::remove_file(path);
}

#[test]
fn terminal_attach_rejects_missing_terminal_and_removes_client() {
    let mut server = test_headless_server();
    let (writer, control_rx, _render_rx) = test_client_writer();

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 7,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::TerminalAnsi,
        keybindings: None,
        direct_attach_requested: true,
        options: Default::default(),
        writer,
    }));
    assert!(server.clients.contains_key(&7));

    assert!(
        !server.handle_server_event(ServerEvent::ClientAttachTerminal {
            client_id: 7,
            terminal_id: "term_missing".to_owned(),
            takeover: false,
        })
    );
    assert!(!server.clients.contains_key(&7));
    let reason = read_server_shutdown_reason(control_rx.recv().expect("shutdown message"));
    assert_eq!(
        reason,
        Some("terminal attach failed: terminal term_missing not found".to_owned())
    );
}

#[test]
fn pending_terminal_attach_client_does_not_affect_headless_deadline() {
    let mut server = test_headless_server();
    server
        .app
        .state
        .sessions
        .push(crate::workspace::Workspace::test_new("test"));
    let (writer, _control_rx, _render_rx) = test_client_writer();

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 7,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::TerminalAnsi,
        keybindings: None,
        direct_attach_requested: true,
        options: Default::default(),
        writer,
    }));

    assert!(!server.has_app_client());
    assert_eq!(
        server
            .app
            .next_headless_loop_deadline(Instant::now(), false),
        None
    );
}

#[test]
fn writerless_app_client_does_not_affect_headless_deadline() {
    let mut server = test_headless_server();
    server
        .app
        .state
        .sessions
        .push(crate::workspace::Workspace::test_new("test"));
    let (writer, _control_rx, _render_rx) = test_client_writer();

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 7,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: None,
        direct_attach_requested: false,
        options: Default::default(),
        writer,
    }));
    assert!(server.has_app_client());

    server.clients.get_mut(&7).expect("client").writer = None;

    assert!(!server.has_app_client());
    assert_eq!(
        server
            .app
            .next_headless_loop_deadline(Instant::now(), false),
        None
    );
}

#[test]
fn terminal_attach_client_exits_when_attached_pane_dies() {
    let mut server = test_headless_server();
    let workspace = crate::workspace::Workspace::test_new("attached");
    let pane_id = workspace.tabs[0].root_pane;
    server.app.state.sessions = vec![workspace];
    server.app.state.ensure_test_terminals();
    let terminal_id = server.app.state.sessions[0]
        .pane_state(pane_id)
        .expect("pane")
        .attached_terminal_id
        .to_string();
    let (writer, control_rx, _render_rx) = test_client_writer();

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 7,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::TerminalAnsi,
        keybindings: None,
        direct_attach_requested: true,
        options: Default::default(),
        writer,
    }));
    assert!(
        server.handle_server_event(ServerEvent::ClientAttachTerminal {
            client_id: 7,
            terminal_id: terminal_id.clone(),
            takeover: false,
        })
    );
    assert_eq!(server.terminal_attach_owners.get(&terminal_id), Some(&7));

    assert!(
        server.handle_internal_event_with_forwarding(AppEvent::PaneDied {
            pane_id,
            interrupted: false
        })
    );

    assert!(!server.clients.contains_key(&7));
    assert!(!server.terminal_attach_owners.contains_key(&terminal_id));
    let reason = read_server_shutdown_reason(control_rx.recv().expect("shutdown message"));
    assert_eq!(reason, Some(format!("terminal {terminal_id} exited")));
}

#[test]
fn terminal_attach_scroll_moves_attached_runtime_viewport() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut bytes = Vec::new();
    for line in 0..80 {
        bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
    }
    let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 4096, &bytes);

    apply_terminal_attach_scroll(
        &runtime,
        AttachScrollSource::Wheel,
        AttachScrollDirection::Up,
        3,
        None,
        None,
        0,
    )
    .expect("scroll up");
    let metrics = runtime.scroll_metrics().expect("scroll metrics");
    assert_eq!(metrics.offset_from_bottom, 3);

    apply_terminal_attach_scroll(
        &runtime,
        AttachScrollSource::Wheel,
        AttachScrollDirection::Down,
        2,
        None,
        None,
        0,
    )
    .expect("scroll down");
    let metrics = runtime.scroll_metrics().expect("scroll metrics");
    assert_eq!(metrics.offset_from_bottom, 1);
    drop(runtime);
    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn priority_drain_coalesces_terminal_attach_host_wheel_scroll() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut server = test_headless_server();
    let terminal_id = crate::terminal::TerminalId::alloc();
    let terminal_id_string = terminal_id.to_string();
    let mut bytes = Vec::new();
    for line in 0..80 {
        bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
    }
    let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 4096, &bytes);
    server.app.state.terminals.insert(
        terminal_id.clone(),
        crate::terminal::TerminalState::new(terminal_id.clone(), "/tmp".into()),
    );
    server
        .app
        .terminal_runtimes
        .insert(terminal_id.clone(), runtime);
    let pane_id = show_terminal_in_a_session(&mut server, &terminal_id);
    server.clients.insert(
        7,
        ClientConnection::new_with_mode(
            ClientConnectionMode::TerminalAttach {
                terminal_id: terminal_id_string,
            },
            None,
            (20, 5),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            false,
            None,
        ),
    );

    server
        .server_input_tx
        .send(test_attach_wheel_scroll(7, AttachScrollDirection::Up, 3))
        .expect("queue first scroll");
    server
        .server_input_tx
        .send(test_attach_wheel_scroll(7, AttachScrollDirection::Up, 4))
        .expect("queue second scroll");
    server
        .server_input_tx
        .send(test_attach_wheel_scroll(7, AttachScrollDirection::Up, 5))
        .expect("queue third scroll");

    assert!(server.drain_priority_input_events());
    let runtime = server
        .app
        .terminal_runtimes
        .get(&terminal_id)
        .expect("runtime after drain");
    assert_eq!(
        runtime
            .scroll_metrics()
            .expect("scroll metrics")
            .offset_from_bottom,
        12
    );
    assert_eq!(server.app.input_render_bypass, Some(pane_id));

    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn keys_that_begin_longer_sequences_are_not_joined() {
    let mut server = test_headless_server();
    for data in [&b"a"[..], b"b", b"\x1b", b"c", b"d", b"\x1b[", b"A"] {
        server
            .server_input_tx
            .send(ServerEvent::ClientInput {
                client_id: 1,
                data: data.to_vec(),
                received_at: Instant::now(),
            })
            .expect("queue input");
    }
    let mut drained = DrainedInput::default();
    let mut pending = None;
    let mut joined = Vec::new();
    while let Some(event) = pending
        .take()
        .or_else(|| server.next_priority_input_event(&mut drained))
    {
        match server.coalesce_priority_input_event(event, &mut pending, &mut drained) {
            ServerEvent::ClientInput { data, .. } => joined.push(data),
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert_eq!(joined, [&b"ab"[..], b"\x1b", b"cd", b"\x1b[", b"A"]);
}

#[test]
fn priority_drain_limits_terminal_attach_host_wheel_scroll_burst() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut server = test_headless_server();
    let terminal_id = crate::terminal::TerminalId::alloc();
    let terminal_id_string = terminal_id.to_string();
    let mut bytes = Vec::new();
    for line in 0..200 {
        bytes.extend_from_slice(format!("line {line:03}\r\n").as_bytes());
    }
    let runtime =
        crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 16 * 1024, &bytes);
    server.app.state.terminals.insert(
        terminal_id.clone(),
        crate::terminal::TerminalState::new(terminal_id.clone(), "/tmp".into()),
    );
    server
        .app
        .terminal_runtimes
        .insert(terminal_id.clone(), runtime);
    server.clients.insert(
        7,
        ClientConnection::new_with_mode(
            ClientConnectionMode::TerminalAttach {
                terminal_id: terminal_id_string,
            },
            None,
            (20, 5),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            false,
            None,
        ),
    );

    for _ in 0..(PRIORITY_INPUT_DRAIN_LIMIT + 10) {
        server
            .server_input_tx
            .send(test_attach_wheel_scroll(7, AttachScrollDirection::Up, 1))
            .expect("queue scroll");
    }

    assert!(server.drain_priority_input_events());
    let runtime = server
        .app
        .terminal_runtimes
        .get(&terminal_id)
        .expect("runtime after drain");
    assert_eq!(
        runtime
            .scroll_metrics()
            .expect("scroll metrics")
            .offset_from_bottom,
        PRIORITY_INPUT_DRAIN_LIMIT
    );
    assert!(server.server_input_rx.try_recv().is_ok());

    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn priority_drain_preserves_terminal_attach_mouse_report_wheel_events() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut server = test_headless_server();
    let terminal_id = crate::terminal::TerminalId::alloc();
    let terminal_id_string = terminal_id.to_string();
    let (runtime, mut input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            20,
            5,
            0,
            b"\x1b[?1000h\x1b[?1006h",
            4,
        );
    server.app.state.terminals.insert(
        terminal_id.clone(),
        crate::terminal::TerminalState::new(terminal_id.clone(), "/tmp".into()),
    );
    server.app.terminal_runtimes.insert(terminal_id, runtime);
    server.clients.insert(
        7,
        ClientConnection::new_with_mode(
            ClientConnectionMode::TerminalAttach {
                terminal_id: terminal_id_string,
            },
            None,
            (20, 5),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            false,
            None,
        ),
    );

    server
        .server_input_tx
        .send(test_attach_wheel_scroll(7, AttachScrollDirection::Up, 3))
        .expect("queue first scroll");
    server
        .server_input_tx
        .send(test_attach_wheel_scroll(7, AttachScrollDirection::Up, 3))
        .expect("queue second scroll");

    assert!(server.drain_priority_input_events());
    assert_eq!(
        input_rx.try_recv().expect("first wheel report"),
        Bytes::from_static(b"\x1b[<64;1;1M")
    );
    assert_eq!(
        input_rx.try_recv().expect("second wheel report"),
        Bytes::from_static(b"\x1b[<64;1;1M")
    );
    assert!(input_rx.try_recv().is_err());

    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn terminal_attach_input_resets_scrolled_viewport() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut bytes = Vec::new();
    for line in 0..80 {
        bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
    }
    let (runtime, mut input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            20, 5, 4096, &bytes, 4,
        );

    runtime.scroll_up(4);
    assert_eq!(
        runtime
            .scroll_metrics()
            .expect("scroll metrics")
            .offset_from_bottom,
        4
    );

    apply_terminal_attach_input(&runtime, b"x".to_vec()).expect("attach input");
    assert_eq!(
        runtime
            .scroll_metrics()
            .expect("scroll metrics")
            .offset_from_bottom,
        0
    );
    assert_eq!(
        input_rx.try_recv().expect("forwarded input"),
        Bytes::from("x")
    );

    drop(runtime);
    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn drain_server_events_drains_terminal_attach_input_without_waiting_for_render() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut server = test_headless_server();
    let terminal_id = crate::terminal::TerminalId::alloc();
    let terminal_id_string = terminal_id.to_string();
    let (runtime, mut input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 2);

    server.app.state.terminals.insert(
        terminal_id.clone(),
        crate::terminal::TerminalState::new(terminal_id.clone(), "/tmp".into()),
    );
    server
        .app
        .terminal_runtimes
        .insert(terminal_id.clone(), runtime);
    let pane_id = show_terminal_in_a_session(&mut server, &terminal_id);
    server.clients.insert(
        1,
        ClientConnection::new_with_mode(
            ClientConnectionMode::TerminalAttach {
                terminal_id: terminal_id_string,
            },
            None,
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            false,
            None,
        ),
    );

    server
        .server_event_tx
        .try_send(test_client_input(1, b"a".to_vec()))
        .unwrap();
    server
        .server_event_tx
        .try_send(test_client_input(1, b"b".to_vec()))
        .unwrap();

    assert!(!server.drain_server_events());
    assert_eq!(server.app.input_render_bypass, Some(pane_id));
    assert_eq!(input_rx.try_recv().unwrap(), Bytes::from_static(b"a"));
    assert_eq!(input_rx.try_recv().unwrap(), Bytes::from_static(b"b"));
    assert!(input_rx.try_recv().is_err());
    assert!(server.server_event_rx.try_recv().is_err());
    drop(server);
    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn terminal_attach_page_key_host_scrolls_plain_terminal() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut bytes = Vec::new();
    for line in 0..80 {
        bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
    }
    let (runtime, mut input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            20, 5, 4096, &bytes, 4,
        );

    apply_terminal_attach_scroll(
        &runtime,
        AttachScrollSource::PageKey {
            input: b"\x1b[5~".to_vec(),
        },
        AttachScrollDirection::Up,
        4,
        None,
        None,
        0,
    )
    .expect("page key scroll");

    assert_eq!(
        runtime
            .scroll_metrics()
            .expect("scroll metrics")
            .offset_from_bottom,
        4
    );
    assert!(input_rx.try_recv().is_err());
    drop(runtime);
    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn terminal_attach_page_key_forwards_when_mouse_reporting() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut bytes = b"\x1b[?1000h".to_vec();
    for line in 0..80 {
        bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
    }
    let (runtime, mut input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            20, 5, 4096, &bytes, 4,
        );
    runtime.scroll_up(3);

    apply_terminal_attach_scroll(
        &runtime,
        AttachScrollSource::PageKey {
            input: b"\x1b[5~".to_vec(),
        },
        AttachScrollDirection::Up,
        4,
        None,
        None,
        0,
    )
    .expect("page key forward");

    assert_eq!(
        runtime
            .scroll_metrics()
            .expect("scroll metrics")
            .offset_from_bottom,
        0
    );
    assert_eq!(
        input_rx.try_recv().expect("forwarded page key"),
        Bytes::from_static(b"\x1b[5~")
    );
    drop(runtime);
    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn virtual_render_produces_nonempty_buffer() {
    let mut state = AppState::test_new();
    let area = Rect::new(0, 0, 80, 24);
    let (buffer, _cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);
    assert_eq!(buffer.area.width, 80);
    assert_eq!(buffer.area.height, 24);
}

#[test]
fn virtual_render_without_frame_cursor_keeps_cursor_hidden() {
    let mut state = AppState::test_new();
    let area = Rect::new(0, 0, 80, 24);
    let (_buffer, cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);

    assert_eq!(cursor, None);
}

#[tokio::test]
async fn virtual_render_preserves_explicit_frame_cursor_position() {
    let mut state = AppState::test_new();
    let mut ws = crate::workspace::Workspace::test_new("test");
    let pane_id = ws.tabs[0].root_pane;
    ws.insert_test_runtime(
        pane_id,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left"),
    );

    state.sessions = vec![ws];
    state.active_session = Some(0);
    state.selected_session = 0;
    state.mode = crate::app::Mode::Terminal;

    let area = Rect::new(0, 0, 80, 24);
    let (_buffer, cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);
    let pane = state
        .view
        .pane_infos
        .iter()
        .find(|info| info.id == pane_id)
        .expect("focused pane info");

    assert_eq!(
        cursor,
        Some(CursorState {
            x: pane.inner_rect.x + 4,
            y: pane.inner_rect.y,
            visible: true,
            shape: cursor.as_ref().map(|c| c.shape).unwrap_or(0),
        })
    );
}

#[tokio::test]
async fn virtual_render_preserves_hidden_focused_pane_cursor_position() {
    let mut state = AppState::test_new();
    let mut ws = crate::workspace::Workspace::test_new("test");
    let pane_id = ws.tabs[0].root_pane;
    ws.insert_test_runtime(
        pane_id,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left\x1b[?25l"),
    );

    state.sessions = vec![ws];
    state.active_session = Some(0);
    state.selected_session = 0;
    state.mode = crate::app::Mode::Terminal;

    let area = Rect::new(0, 0, 80, 24);
    let (_buffer, cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);
    let pane = state
        .view
        .pane_infos
        .iter()
        .find(|info| info.id == pane_id)
        .expect("focused pane info");

    assert_eq!(
        cursor,
        Some(CursorState {
            x: pane.inner_rect.x + 4,
            y: pane.inner_rect.y,
            visible: false,
            shape: cursor.as_ref().map(|c| c.shape).unwrap_or(0),
        })
    );
}

#[tokio::test]
async fn virtual_render_exposes_hidden_pane_cursor_when_reveal_hidden_for_cjk_ime() {
    let mut state = AppState::test_new();
    state.reveal_hidden_cursor_for_cjk_ime = true;
    let mut ws = crate::workspace::Workspace::test_new("test");
    let pane_id = ws.tabs[0].root_pane;
    ws.insert_test_runtime(
        pane_id,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left\x1b[?25l"),
    );

    state.sessions = vec![ws];
    state.active_session = Some(0);
    state.selected_session = 0;
    state.mode = crate::app::Mode::Terminal;

    let area = Rect::new(0, 0, 80, 24);
    let (_buffer, cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);
    let pane = state
        .view
        .pane_infos
        .iter()
        .find(|info| info.id == pane_id)
        .expect("focused pane info");

    assert_eq!(
        cursor,
        Some(CursorState {
            x: pane.inner_rect.x + 4,
            y: pane.inner_rect.y,
            visible: true,
            shape: state.cjk_ime_cursor_shape,
        })
    );
}

#[tokio::test]
async fn virtual_render_keeps_cursor_hidden_when_scrolled_back_even_with_reveal_hidden_for_cjk_ime()
{
    let mut state = AppState::test_new();
    state.reveal_hidden_cursor_for_cjk_ime = true;
    let mut ws = crate::workspace::Workspace::test_new("test");
    let pane_id = ws.tabs[0].root_pane;
    let mut bytes = Vec::new();
    for line in 0..80 {
        bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
    }
    let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 4096, &bytes);
    ws.insert_test_runtime(pane_id, runtime);

    state.sessions = vec![ws];
    state.active_session = Some(0);
    state.selected_session = 0;
    state.mode = crate::app::Mode::Terminal;

    let area = Rect::new(0, 0, 80, 24);
    let _ = crate::server::render_stream::render_virtual(&mut state, area, true);
    let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();
    let runtime = state
        .runtime_for_pane(&terminal_runtimes, pane_id)
        .expect("pane runtime after initial render");
    runtime.scroll_up(6);
    assert!(crate::ui::pane_is_scrolled_back(runtime));

    let (_buffer, cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);

    assert!(
            cursor.as_ref().is_none_or(|cursor| !cursor.visible),
            "scrolled-back focused pane should keep the cursor hidden even when reveal_hidden_cursor_for_cjk_ime is true; got {cursor:?}",
        );
}

#[tokio::test]
async fn virtual_render_fallback_cursor_when_viewport_none_and_reveal_hidden_for_cjk_ime() {
    let mut state = AppState::test_new();
    state.reveal_hidden_cursor_for_cjk_ime = true;
    let mut ws = crate::workspace::Workspace::test_new("test");
    let pane_id = ws.tabs[0].root_pane;
    // Feed only ?25l with no prior cursor movement — exercises the fallback
    // path for TUIs whose viewport has no cursor position.
    ws.insert_test_runtime(
        pane_id,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"\x1b[?25l"),
    );

    state.sessions = vec![ws];
    state.active_session = Some(0);
    state.selected_session = 0;
    state.mode = crate::app::Mode::Terminal;

    let area = Rect::new(0, 0, 80, 24);
    let (_buffer, cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);
    let pane = state
        .view
        .pane_infos
        .iter()
        .find(|info| info.id == pane_id)
        .expect("focused pane info");

    assert_eq!(
        cursor,
        Some(CursorState {
            x: pane.inner_rect.x,
            y: pane.inner_rect.y,
            visible: true,
            shape: state.cjk_ime_cursor_shape,
        }),
        "fallback should anchor at pane top-left with the configured shape",
    );
}

#[tokio::test]
async fn virtual_render_omits_focused_pane_cursor_while_mobile_switcher_open() {
    let mut state = AppState::test_new();
    let mut ws = crate::workspace::Workspace::test_new("test");
    let pane_id = ws.tabs[0].root_pane;
    ws.insert_test_runtime(
        pane_id,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left"),
    );

    state.sessions = vec![ws];
    state.active_session = Some(0);
    state.selected_session = 0;
    state.mode = crate::app::Mode::Navigate;

    let area = Rect::new(0, 0, 44, 24);
    let (_buffer, cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);

    assert_eq!(cursor, None);
}

#[tokio::test]
async fn virtual_render_hides_focused_pane_cursor_while_scrolled_back() {
    let mut state = AppState::test_new();
    let mut ws = crate::workspace::Workspace::test_new("test");
    let pane_id = ws.tabs[0].root_pane;
    let mut bytes = Vec::new();
    for line in 0..80 {
        bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
    }
    let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 4096, &bytes);
    ws.insert_test_runtime(pane_id, runtime);

    state.sessions = vec![ws];
    state.active_session = Some(0);
    state.selected_session = 0;
    state.mode = crate::app::Mode::Terminal;

    let area = Rect::new(0, 0, 80, 24);
    let _ = crate::server::render_stream::render_virtual(&mut state, area, true);
    let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();
    let runtime = state
        .runtime_for_pane(&terminal_runtimes, pane_id)
        .expect("pane runtime after initial render");
    runtime.scroll_up(6);
    assert!(crate::ui::pane_is_scrolled_back(runtime));

    let (_buffer, cursor) = crate::server::render_stream::render_virtual(&mut state, area, true);

    assert!(
        cursor.as_ref().is_none_or(|cursor| !cursor.visible),
        "cursor: {cursor:?}"
    );
}

#[test]
fn latest_active_client_drives_shared_size_theme_and_fallback() {
    let mut server = test_headless_server();

    server.clients.insert(
        1,
        ClientConnection::new(
            (160, 45),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme {
                foreground: Some(crate::terminal_theme::RgbColor {
                    r: 0xaa,
                    g: 0xbb,
                    b: 0xcc,
                }),
                background: Some(crate::terminal_theme::RgbColor {
                    r: 0x11,
                    g: 0x22,
                    b: 0x33,
                }),
                ..Default::default()
            },
            None,
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme {
                foreground: Some(crate::terminal_theme::RgbColor {
                    r: 0x10,
                    g: 0x20,
                    b: 0x30,
                }),
                background: Some(crate::terminal_theme::RgbColor {
                    r: 0xdd,
                    g: 0xee,
                    b: 0xff,
                }),
                ..Default::default()
            },
            None,
            2,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );

    assert!(server.promote_client_to_foreground(1));
    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.effective_size, (160, 45));
    assert_eq!(
        server.app.state.host_terminal_theme,
        server.clients[&1].host_terminal_theme
    );

    assert!(server.promote_client_to_foreground(2));
    assert_eq!(server.foreground_client_id, Some(2));
    assert_eq!(server.effective_size, (80, 24));
    assert_eq!(
        server.app.state.host_terminal_theme,
        server.clients[&2].host_terminal_theme
    );

    assert!(server.remove_client(2));
    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.effective_size, (160, 45));
    assert_eq!(
        server.app.state.host_terminal_theme,
        server.clients[&1].host_terminal_theme
    );
}

#[test]
fn focus_lost_updates_client_without_promoting_foreground() {
    let mut server = test_headless_server();

    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            Some(true),
            2,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(2);
    server.sync_foreground_client_state();

    let changed = server.handle_server_event(test_client_input(1, b"\x1b[O".to_vec()));

    assert!(!changed);
    assert_eq!(server.foreground_client_id, Some(2));
    assert_eq!(server.clients[&1].outer_terminal_focus, Some(false));
    assert_eq!(server.app.state.outer_terminal_focus, Some(true));
}

#[test]
fn focus_gained_promotes_client_to_foreground() {
    let mut server = test_headless_server();

    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            Some(true),
            2,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(2);
    server.sync_foreground_client_state();

    let changed = server.handle_server_event(test_client_input(1, b"\x1b[I".to_vec()));

    assert!(changed);
    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.clients[&1].outer_terminal_focus, Some(true));
    assert_eq!(server.app.state.outer_terminal_focus, Some(true));
}

#[test]
fn foreground_client_focus_event_updates_app_focus_state() {
    let mut server = test_headless_server();

    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            Some(true),
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();

    let changed = server.handle_server_event(test_client_input(1, b"\x1b[O".to_vec()));

    assert!(!changed);
    assert_eq!(server.clients[&1].outer_terminal_focus, Some(false));
    assert_eq!(server.app.state.outer_terminal_focus, Some(false));
}

#[test]
fn background_client_resize_does_not_promote_foreground() {
    let mut server = test_headless_server();
    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();

    assert!(server.handle_server_event(ServerEvent::ClientResize {
        client_id: 2,
        cols: 100,
        rows: 30,
        cell_width_px: 9,
        cell_height_px: 18,
    }));

    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.effective_size, (120, 40));
    assert_eq!(server.clients[&2].terminal_size, (100, 30));
    assert_eq!(server.clients[&2].cell_size.width_px, 9);
    assert_eq!(server.clients[&2].cell_size.height_px, 18);
}

struct ConnectedClient {
    id: u64,
    control: ControlReceiver,
    _render: RenderReceiver,
}

impl ConnectedClient {
    fn was_told_to_detach(&self) -> bool {
        std::iter::from_fn(|| self.control.recv_timeout(Duration::ZERO).ok()).any(|bytes| {
            matches!(
                read_server_message(bytes),
                ServerMessage::ServerShutdown { reason: Some(reason) } if reason == "detached"
            )
        })
    }
}

fn connect_client(
    server: &mut HeadlessServer,
    id: u64,
    (cols, rows): (u16, u16),
    options: crate::protocol::AttachOptions,
) -> ConnectedClient {
    let (writer, control, _render) = test_client_writer();
    server.handle_server_event(ServerEvent::ClientConnected {
        client_id: id,
        cols,
        rows,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: None,
        direct_attach_requested: false,
        options,
        writer,
    });
    ConnectedClient {
        id,
        control,
        _render,
    }
}

fn resize_client(server: &mut HeadlessServer, id: u64, (cols, rows): (u16, u16)) -> bool {
    server.handle_server_event(ServerEvent::ClientResize {
        client_id: id,
        cols,
        rows,
        cell_width_px: 0,
        cell_height_px: 0,
    })
}

const READ_ONLY: crate::protocol::AttachOptions = crate::protocol::AttachOptions {
    read_only: true,
    detach_others: false,
};

#[test]
fn window_size_setting_picks_the_shared_size() {
    use crate::config::WindowSizeConfig;
    let mut server = test_headless_server();
    let _wide = connect_client(&mut server, 1, (160, 30), Default::default());
    let _tall = connect_client(&mut server, 2, (100, 50), Default::default());
    assert_eq!(server.effective_size, (160, 30));

    server.app.state.window_size = WindowSizeConfig::Largest;
    assert!(server.sync_shared_size());
    assert_eq!(server.effective_size, (160, 50));
    server.handle_server_event(test_client_input(2, b"x".to_vec()));
    assert_eq!(server.foreground_client_id, Some(2));
    assert_eq!(server.effective_size, (160, 50));

    server.app.state.window_size = WindowSizeConfig::Smallest;
    assert!(server.sync_shared_size());
    assert_eq!(server.effective_size, (100, 30));
    assert!(resize_client(&mut server, 1, (90, 40)));
    assert_eq!(server.effective_size, (90, 40));
    assert_eq!(server.foreground_client_id, Some(2));
    let area = server.app.state.view.terminal_area;
    assert!(area.right() <= 90 && area.bottom() <= 40, "{area:?}");

    server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 1 });
    assert_eq!(server.effective_size, (100, 50));
}

#[test]
fn read_only_client_changes_nothing() {
    let mut server = test_headless_server();
    server.app.state.sessions = vec![test_workspace("one")];
    server.app.state.active_session = Some(0);
    server.app.state.mode = crate::app::Mode::Terminal;
    let _user = connect_client(&mut server, 1, (120, 40), Default::default());
    let viewer = connect_client(&mut server, 2, (60, 20), READ_ONLY);
    let theme = server.app.state.host_terminal_theme;

    for input in [
        &b"\x02"[..],
        b"c",
        b"\x1b[<0;1;1M",
        b"\x1b[200~text\x1b[201~",
        b"\x1b[I",
        b"\x1b]11;rgb:1111/2222/3333\x1b\\",
    ] {
        server.handle_server_event(test_client_input(viewer.id, input.to_vec()));
        assert_eq!(server.app.state.mode, crate::app::Mode::Terminal);
    }
    assert!(resize_client(&mut server, viewer.id, (70, 25)));
    assert!(
        !server.handle_server_event(ServerEvent::ClientClipboardImage {
            client_id: viewer.id,
            extension: "png".into(),
            data: vec![1],
        })
    );
    assert!(
        !server.handle_server_event(ServerEvent::ClientAttachTerminal {
            client_id: viewer.id,
            terminal_id: "any".into(),
            takeover: true,
        })
    );

    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.effective_size, (120, 40));
    assert_eq!(server.app.state.host_terminal_theme, theme);
    assert_eq!(server.app.state.sessions[0].tabs.len(), 1);
    assert_eq!(server.clients[&viewer.id].terminal_size, (70, 25));
    assert!(!viewer.was_told_to_detach());
}

#[test]
fn read_only_client_keeps_the_size_of_the_last_client() {
    let mut server = test_headless_server();
    connect_client(&mut server, 1, (120, 40), Default::default());
    server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 1 });
    let _viewer = connect_client(&mut server, 2, (60, 20), READ_ONLY);

    assert_eq!(server.foreground_client_id, None);
    assert_eq!(server.effective_size, (120, 40));
}

#[test]
fn read_only_client_can_detach_itself() {
    let mut server = test_headless_server();
    let user = connect_client(&mut server, 1, (120, 40), Default::default());
    let viewer = connect_client(&mut server, 2, (60, 20), READ_ONLY);

    for input in [&b"d"[..], b"\x02", b"x", b"d"] {
        server.handle_server_event(test_client_input(viewer.id, input.to_vec()));
    }
    assert!(!viewer.was_told_to_detach());
    server.handle_server_event(test_client_input(viewer.id, b"\x02d".to_vec()));
    assert!(viewer.was_told_to_detach());
    assert!(!user.was_told_to_detach());
}

/// Shows a terminal in a session and attaches client `id` directly to it.
fn connect_terminal_client(
    server: &mut HeadlessServer,
    id: u64,
) -> (crate::layout::PaneId, ConnectedClient) {
    let terminal_id = crate::terminal::TerminalId::alloc();
    let pane_id = show_terminal_in_a_session(server, &terminal_id);
    let (writer, control, _render) = test_client_writer();
    let mode = ClientConnectionMode::TerminalAttach {
        terminal_id: terminal_id.to_string(),
    };
    server.clients.insert(
        id,
        ClientConnection::new_with_mode(
            mode,
            None,
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            id,
            false,
            Some(writer),
        ),
    );
    let client = ConnectedClient {
        id,
        control,
        _render,
    };
    (pane_id, client)
}

#[test]
fn attaching_can_detach_a_client_of_a_single_terminal() {
    let mut server = test_headless_server();
    let (_, direct) = connect_terminal_client(&mut server, 1);
    let options = crate::protocol::AttachOptions {
        read_only: false,
        detach_others: true,
    };
    let last = connect_client(&mut server, 2, (100, 30), options);

    assert!(direct.was_told_to_detach());
    assert!(!last.was_told_to_detach());
    assert_eq!(server.clients.len(), 1);
}

#[test]
fn a_detached_client_can_neither_attach_nor_paste() {
    let mut server = test_headless_server();
    let terminal_id = crate::terminal::TerminalId::alloc();
    server.app.state.terminals.insert(
        terminal_id.clone(),
        crate::terminal::TerminalState::new(terminal_id.clone(), "/tmp".into()),
    );
    show_terminal_in_a_session(&mut server, &terminal_id);
    let (writer, control, _render) = test_client_writer();
    server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 1,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: None,
        direct_attach_requested: true,
        options: Default::default(),
        writer,
    });
    let pending = ConnectedClient {
        id: 1,
        control,
        _render,
    };
    let options = crate::protocol::AttachOptions {
        read_only: false,
        detach_others: true,
    };
    let _last = connect_client(&mut server, 2, (100, 30), options);
    assert!(pending.was_told_to_detach());

    server.handle_server_event(ServerEvent::ClientAttachTerminal {
        client_id: pending.id,
        terminal_id: terminal_id.to_string(),
        takeover: true,
    });
    assert!(server.terminal_attach_owners.is_empty());
    assert!(
        !server.handle_server_event(ServerEvent::ClientClipboardImage {
            client_id: pending.id,
            extension: "png".into(),
            data: b"image".to_vec(),
        })
    );
}

#[test]
fn a_client_that_was_told_to_detach_can_no_longer_type_or_paste() {
    let mut server = test_headless_server();
    let client = connect_client(&mut server, 1, (80, 24), Default::default());
    server.app.state.mode = crate::app::Mode::Navigate;
    server.detach_client(client.id);

    assert!(!server.handle_server_event(test_client_input(client.id, b"\x1b".to_vec())));
    assert_eq!(server.app.state.mode, crate::app::Mode::Navigate);
    assert!(
        !server.handle_server_event(ServerEvent::ClientClipboardImage {
            client_id: client.id,
            extension: "png".into(),
            data: b"image".to_vec(),
        })
    );
}

#[test]
fn a_client_of_a_single_terminal_hears_its_bell() {
    let mut server = test_headless_server();
    let app = connect_client(&mut server, 1, (100, 30), Default::default());
    let (pane_id, direct) = connect_terminal_client(&mut server, 2);
    let bells = |client: &ConnectedClient| {
        std::iter::from_fn(|| client.control.recv_timeout(Duration::ZERO).ok())
            .filter(|bytes| read_server_message(bytes.clone()) == ServerMessage::Bell)
            .count()
    };
    let ring = |server: &mut HeadlessServer| {
        server.handle_internal_event_with_forwarding(AppEvent::PaneAlert {
            pane_id,
            alert: PaneAlert::Bell,
        });
    };

    ring(&mut server);
    assert_eq!((bells(&app), bells(&direct)), (0, 1));

    server.handle_server_event(ServerEvent::ClientDisconnected {
        client_id: direct.id,
    });
    ring(&mut server);
    assert_eq!(bells(&app), 1);
}

#[test]
fn attaching_can_detach_the_other_clients() {
    let mut server = test_headless_server();
    let first = connect_client(&mut server, 1, (120, 40), Default::default());
    let second = connect_client(&mut server, 2, (80, 24), Default::default());
    let last = connect_client(
        &mut server,
        3,
        (100, 30),
        crate::protocol::AttachOptions {
            read_only: false,
            detach_others: true,
        },
    );

    assert!(first.was_told_to_detach());
    assert!(second.was_told_to_detach());
    assert!(!last.was_told_to_detach());
    assert_eq!(server.clients.len(), 1);
    assert_eq!(server.foreground_client_id, Some(3));
    assert_eq!(server.effective_size, (100, 30));
    // Their connections close later.
    server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 1 });
    assert_eq!(server.foreground_client_id, Some(3));
}

#[test]
fn background_client_attach_does_not_change_effective_size() {
    let mut server = test_headless_server();
    let (active_writer, _active_control, _active_render) = test_client_writer();
    let (mirror_writer, _mirror_control, _mirror_render) = test_client_writer();

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 1,
        cols: 120,
        rows: 40,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: None,
        direct_attach_requested: false,
        options: Default::default(),
        writer: active_writer,
    }));
    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.effective_size, (120, 40));

    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 2,
        cols: 80,
        rows: 24,
        cell_width_px: 9,
        cell_height_px: 18,
        render_encoding: RenderEncoding::SemanticFrame,
        keybindings: None,
        direct_attach_requested: false,
        options: Default::default(),
        writer: mirror_writer,
    }));

    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.effective_size, (120, 40));
    assert_eq!(server.clients[&2].terminal_size, (80, 24));
    assert_eq!(server.clients[&2].cell_size.width_px, 9);
    assert_eq!(server.clients[&2].cell_size.height_px, 18);
}

#[test]
fn background_client_cell_size_only_resize_does_not_request_global_render() {
    let mut server = test_headless_server();
    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();

    assert!(!server.handle_server_event(ServerEvent::ClientResize {
        client_id: 2,
        cols: 80,
        rows: 24,
        cell_width_px: 9,
        cell_height_px: 18,
    }));

    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.effective_size, (120, 40));
    assert_eq!(server.clients[&2].terminal_size, (80, 24));
    assert_eq!(server.clients[&2].cell_size.width_px, 9);
    assert_eq!(server.clients[&2].cell_size.height_px, 18);
}

#[test]
fn foreground_client_resize_updates_shared_size() {
    let mut server = test_headless_server();
    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();

    assert!(server.handle_server_event(ServerEvent::ClientResize {
        client_id: 1,
        cols: 100,
        rows: 30,
        cell_width_px: 9,
        cell_height_px: 18,
    }));

    assert_eq!(server.foreground_client_id, Some(1));
    assert_eq!(server.effective_size, (100, 30));
}

#[test]
fn app_client_lone_escape_closes_navigate_mode() {
    let mut server = test_headless_server();
    server.app.state.sessions = vec![test_workspace("test")];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Navigate;
    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            Some(true),
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();

    assert!(server.handle_server_event(test_client_input(1, b"\x1b".to_vec())));

    assert_eq!(server.app.state.mode, crate::app::Mode::Terminal);
}

#[tokio::test]
async fn split_default_background_response_updates_theme_without_forwarding_tail() {
    let mut server = test_headless_server();
    let mut workspace = test_workspace("test");
    let focused = workspace.focused_pane_id().unwrap();
    let (runtime, mut rx) = crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
    workspace.tabs[0].runtimes.insert(focused, runtime);
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;
    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            Some(true),
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();

    let _ = server.handle_server_event(test_client_input(1, b"\x1b]".to_vec()));
    assert!(rx.try_recv().is_err());

    assert!(server.handle_server_event(test_client_input(1, b"11;#123456\x07".to_vec())));

    assert!(rx.try_recv().is_err());
    assert_eq!(
        server.clients[&1].host_terminal_theme.background,
        Some(crate::terminal_theme::RgbColor {
            r: 0x12,
            g: 0x34,
            b: 0x56,
        })
    );
    assert_eq!(
        server.app.state.host_terminal_theme.background,
        Some(crate::terminal_theme::RgbColor {
            r: 0x12,
            g: 0x34,
            b: 0x56,
        })
    );
}

#[test]
fn render_and_stream_uses_each_client_terminal_size() {
    let mut server = test_headless_server();
    server.app.state.sessions = vec![test_workspace("test")];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (desktop_tx, _desktop_control_rx, desktop_rx) = test_client_writer();
    let (phone_tx, _phone_control_rx, phone_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(desktop_tx),
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(phone_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();

    server.render_and_stream();

    let desktop_frame = read_server_frame(desktop_rx.recv().expect("desktop frame"));
    let phone_frame = read_server_frame(phone_rx.recv().expect("phone frame"));

    assert_eq!((desktop_frame.width, desktop_frame.height), (120, 40));
    assert_eq!((phone_frame.width, phone_frame.height), (80, 24));
}

#[test]
fn render_and_stream_does_not_expand_beyond_shared_app_frame() {
    let mut server = test_headless_server();
    server.app.state.sessions = vec![crate::workspace::Workspace::test_new("test")];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (foreground_tx, _foreground_control_rx, foreground_rx) = test_client_writer();
    let (background_tx, _background_control_rx, background_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(foreground_tx),
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(background_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();

    server.render_and_stream();

    let foreground_frame = read_server_frame(foreground_rx.recv().expect("foreground frame"));
    let background_frame = read_server_frame(background_rx.recv().expect("background frame"));

    assert_eq!((foreground_frame.width, foreground_frame.height), (80, 24));
    assert_eq!((background_frame.width, background_frame.height), (120, 40));
}

#[test]
fn latency_critical_render_publishes_active_then_mirrors() {
    let mut server = test_headless_server();
    server.app.state.sessions = vec![crate::workspace::Workspace::test_new("test")];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (foreground_tx, _foreground_control_rx, foreground_rx) = test_client_writer();
    let (background_tx, _background_control_rx, background_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(foreground_tx),
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(background_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();
    server.latency_critical_client_id = Some(1);

    server.render_and_stream();

    let foreground_frame = read_server_frame(
        foreground_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("foreground frame"),
    );
    assert_eq!((foreground_frame.width, foreground_frame.height), (80, 24));
    let background_frame = read_server_frame(
        background_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("background mirror frame"),
    );
    assert_eq!((background_frame.width, background_frame.height), (80, 24));
}

#[test]
fn full_background_mirror_slot_keeps_latest_frame_without_drain_event() {
    let mut server = test_headless_server();
    server.app.state.sessions = vec![crate::workspace::Workspace::test_new("test")];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (foreground_tx, _foreground_control_rx, foreground_rx) = test_client_writer();
    let (background_tx, _background_control_rx, background_rx) = test_client_writer();
    background_tx
        .render
        .publish(blank_render_job())
        .expect("pre-fill background render queue");

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(foreground_tx),
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(background_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();
    server.latency_critical_client_id = Some(1);

    server.render_and_stream();
    let foreground_frame = read_server_frame(
        foreground_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("foreground frame"),
    );
    assert_eq!((foreground_frame.width, foreground_frame.height), (80, 24));

    let background_frame = recv_server_frame_within(
        &background_rx,
        Duration::from_millis(100),
        "latest background frame",
    );
    assert_eq!((background_frame.width, background_frame.height), (80, 24));
}

#[test]
fn render_targets_prioritize_foreground_client() {
    let mut clients = HashMap::new();
    let (background_writer, _background_control_rx, _background_render_rx) = test_client_writer();
    let (foreground_writer, _foreground_control_rx, _foreground_render_rx) = test_client_writer();
    clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(background_writer),
        ),
    );
    clients.insert(
        2,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(foreground_writer),
        ),
    );

    let targets = render_targets(&clients, Some(2));

    assert_eq!(targets.first().map(|target| target.0), Some(2));
}

#[test]
fn render_and_stream_restores_foreground_view_geometry() {
    let mut server = test_headless_server();
    server.app.state.sessions = vec![crate::workspace::Workspace::test_new("test")];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (foreground_tx, _foreground_control_rx, _foreground_rx) = test_client_writer();
    let (background_tx, _background_control_rx, _background_rx) = test_client_writer();
    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(foreground_tx),
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(background_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();
    let foreground_terminal_area = server.app.state.view.terminal_area;

    server.render_and_stream();

    assert_eq!(
        server.app.state.view.terminal_area,
        foreground_terminal_area
    );
}

#[tokio::test]
async fn resize_shared_runtime_resizes_background_tabs() {
    let mut server = test_headless_server();
    let mut workspace = crate::workspace::Workspace::test_new("test");
    let background_tab = workspace.test_add_tab(Some("background"));
    let active_pane = workspace.tabs[0].root_pane;
    let background_pane = workspace.tabs[background_tab].root_pane;
    workspace.tabs[0].runtimes.insert(
        active_pane,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
    );
    workspace.tabs[background_tab].runtimes.insert(
        background_pane,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
    );
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();

    let terminal_area = server.app.state.view.terminal_area;
    let expected = (terminal_area.height, terminal_area.width);
    assert_eq!(
        server
            .app
            .state
            .runtime_for_pane(&server.app.terminal_runtimes, active_pane)
            .unwrap()
            .current_size(),
        expected
    );
    assert_eq!(
        server
            .app
            .state
            .runtime_for_pane(&server.app.terminal_runtimes, background_pane)
            .unwrap()
            .current_size(),
        expected
    );
}

#[test]
fn terminal_attach_disconnect_restores_app_pane_size() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _runtime_guard = rt.enter();
    let mut server = test_headless_server();
    let workspace = crate::workspace::Workspace::test_new("test");
    let pane_id = workspace.tabs[0].root_pane;
    let terminal_id = workspace.terminal_id(pane_id).expect("terminal id").clone();
    let terminal_id_string = terminal_id.to_string();
    server.app.state.sessions = vec![workspace];
    server.app.state.ensure_test_terminals();
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;
    server.app.terminal_runtimes.insert(
        terminal_id.clone(),
        crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
    );
    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            None,
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();
    let expected_app_size = server
        .app
        .terminal_runtimes
        .get(&terminal_id)
        .expect("runtime")
        .current_size();
    assert_ne!(expected_app_size, (24, 80));

    let (writer, _control_rx, _render_rx) = test_client_writer();
    assert!(server.handle_server_event(ServerEvent::ClientConnected {
        client_id: 2,
        cols: 80,
        rows: 24,
        cell_width_px: 0,
        cell_height_px: 0,
        render_encoding: RenderEncoding::TerminalAnsi,
        keybindings: None,
        direct_attach_requested: true,
        options: Default::default(),
        writer,
    }));
    assert!(
        server.handle_server_event(ServerEvent::ClientAttachTerminal {
            client_id: 2,
            terminal_id: terminal_id_string.clone(),
            takeover: false,
        })
    );
    assert_eq!(server.foreground_client_id, Some(1));
    assert!(server
        .app
        .state
        .direct_attach_resize_locks
        .contains(&terminal_id));
    assert_eq!(
        server
            .app
            .terminal_runtimes
            .get(&terminal_id)
            .expect("runtime")
            .current_size(),
        (24, 80)
    );

    assert!(server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 2 }));

    assert!(!server
        .app
        .state
        .direct_attach_resize_locks
        .contains(&terminal_id));
    assert_eq!(
        server
            .app
            .terminal_runtimes
            .get(&terminal_id)
            .expect("runtime")
            .current_size(),
        expected_app_size
    );
    drop(server);
    drop(_runtime_guard);
    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
}

#[test]
fn render_and_stream_sends_terminal_frame_for_terminal_ansi_client() {
    let mut server = test_headless_server();
    let (client_tx, _client_control_rx, client_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::TerminalAnsi,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);

    server.render_and_stream();

    match read_server_message(
        client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("terminal frame"),
    ) {
        ServerMessage::Terminal(frame) => {
            assert_eq!(frame.seq, 1);
            assert_eq!((frame.width, frame.height), (80, 24));
            assert!(frame.full);
            assert!(!frame.bytes.is_empty());
        }
        other => panic!("expected terminal frame, got {other:?}"),
    }
    assert_eq!(
        server
            .clients
            .get(&1)
            .unwrap()
            .writer
            .as_ref()
            .unwrap()
            .render
            .terminal_seq(),
        Some(1)
    );
}

#[test]
fn terminal_ansi_input_does_not_reset_blit_baseline() {
    let mut server = test_headless_server();
    let (client_tx, _client_control_rx, client_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::TerminalAnsi,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial terminal frame");
    assert_eq!(
        server
            .clients
            .get(&1)
            .unwrap()
            .writer
            .as_ref()
            .unwrap()
            .render
            .terminal_seq()
            .unwrap(),
        1
    );

    assert!(!server.handle_server_event(test_client_input(1, Vec::new())));
    server.render_and_stream();

    assert_eq!(
        server
            .clients
            .get(&1)
            .unwrap()
            .writer
            .as_ref()
            .unwrap()
            .render
            .terminal_seq()
            .unwrap(),
        1
    );
    assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
}

#[tokio::test]
async fn semantic_terminal_input_waits_for_pty_dirty_frame() {
    let _session_env = default_session_env_guard();
    let mut server = test_headless_server();
    let (client_tx, _client_control_rx, client_rx) = test_client_writer();
    let mut workspace = test_workspace("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    let (runtime, mut input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
    workspace.tabs[0].runtimes.insert(pane_id, runtime);
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;
    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial semantic frame");

    assert!(!server.handle_server_event(test_client_input(1, b"j".to_vec())));
    assert_eq!(input_rx.try_recv().unwrap(), Bytes::from_static(b"j"));
    assert!(server.app.input_render_bypass.is_some());

    server.render_and_stream();
    assert!(client_rx.try_recv().is_err());
}

#[tokio::test]
async fn semantic_mouse_report_waits_for_pty_dirty_frame() {
    let _session_env = default_session_env_guard();
    let mut server = test_headless_server();
    let (client_tx, _client_control_rx, client_rx) = test_client_writer();
    let mut workspace = test_workspace("test");
    let pane_id = workspace.focused_pane_id().expect("focused pane");
    let (runtime, mut input_rx) =
        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            80,
            24,
            0,
            b"\x1b[?1002h\x1b[?1006h",
            1,
        );
    workspace.tabs[0].runtimes.insert(pane_id, runtime);
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;
    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial semantic frame");
    let pane = server
        .app
        .state
        .view
        .pane_infos
        .first()
        .expect("pane geometry");
    let mouse_column = pane.inner_rect.x + 1;
    let mouse_row = pane.inner_rect.y + 1;
    let mouse_input = format!("\x1b[<0;{};{}M", mouse_column + 1, mouse_row + 1);

    assert!(!server.handle_server_event(test_client_input(1, mouse_input.into_bytes())));
    assert!(!input_rx.try_recv().unwrap().is_empty());
    assert!(server.app.input_render_bypass.is_some());

    server.render_and_stream();
    assert!(client_rx.try_recv().is_err());
}

#[test]
fn outer_focus_gained_forces_terminal_ansi_full_redraw() {
    let mut server = test_headless_server();
    let (client_tx, _client_control_rx, client_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::TerminalAnsi,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial terminal frame");

    assert!(server.handle_server_event(test_client_input(1, b"\x1b[I".to_vec())));
    server.render_and_stream();

    match read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()) {
        ServerMessage::Terminal(frame) => {
            assert_eq!(frame.seq, 2);
            assert!(frame.full);
        }
        other => panic!("expected terminal frame, got {other:?}"),
    }
}

#[test]
fn outer_focus_gained_does_not_force_terminal_ansi_full_redraw_when_disabled() {
    let mut server = test_headless_server();
    server.app.state.redraw_on_focus_gained = false;
    let (client_tx, _client_control_rx, client_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::TerminalAnsi,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial terminal frame");

    server.handle_server_event(test_client_input(1, b"\x1b[I".to_vec()));
    server.render_and_stream();

    assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
    assert_eq!(server.clients[&1].outer_terminal_focus, Some(true));
    assert_eq!(server.app.state.outer_terminal_focus, Some(true));
    assert_eq!(
        server
            .clients
            .get(&1)
            .unwrap()
            .writer
            .as_ref()
            .unwrap()
            .render
            .terminal_seq()
            .unwrap(),
        1
    );
}

#[test]
fn full_render_latest_slot_advances_terminal_ansi_baseline() {
    let mut server = test_headless_server();
    let (client_tx, _client_control_rx, client_rx) = test_client_writer();
    client_tx
        .render
        .publish(blank_render_job())
        .expect("pre-fill render queue");

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::TerminalAnsi,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);

    server.render_and_stream();

    let mut terminal_seq = None;
    for _ in 0..2 {
        if let ServerMessage::Terminal(frame) =
            read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap())
        {
            terminal_seq = Some(frame.seq);
            break;
        }
    }
    assert_eq!(terminal_seq, Some(1));
    assert_eq!(
        server
            .clients
            .get(&1)
            .unwrap()
            .writer
            .as_ref()
            .unwrap()
            .render
            .terminal_seq()
            .unwrap(),
        1
    );
}

#[test]
fn render_and_stream_skips_identical_frame_sends() {
    let _session_env = default_session_env_guard();
    let mut server = test_headless_server();
    server.app.state.sessions = vec![test_workspace("test")];
    server.app.state.active_session = Some(0);
    server.app.state.selected_session = 0;
    server.app.state.mode = crate::app::Mode::Terminal;

    let (client_tx, _client_control_rx, client_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(client_tx),
        ),
    );
    server.foreground_client_id = Some(1);
    server.sync_foreground_client_state();
    server.resize_shared_runtime_to_effective_size();

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("expected first frame to be sent");

    server.render_and_stream();
    assert!(
        client_rx.try_recv().is_err(),
        "identical frame should not be sent twice"
    );
}

#[tokio::test]
async fn retained_pty_update_streams_dirty_row_from_last_frame() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
    server.render_and_stream();
    let first = read_server_frame(
        client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial frame"),
    );
    assert!(first.cells().any(|cell| cell.symbol == "a"));

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");

    assert!(server.render_retained_pty_update_and_stream());
    let patched = read_server_frame(
        client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained frame"),
    );
    assert!(patched.cells().any(|cell| cell.symbol == "Z"));
    assert_eq!((patched.width, patched.height), (80, 24));
}

#[tokio::test]
async fn retained_pty_update_streams_to_multiple_app_clients() {
    let (mut server, first_rx, pane_id) = retained_test_server(b"aaaa");
    let (second_tx, _second_control_rx, second_rx) = test_client_writer();
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(second_tx),
        ),
    );

    server.render_and_stream();
    let _ = first_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial first frame");
    let _ = second_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial second frame");

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");

    assert!(server.render_retained_pty_update_and_stream());
    let first_patched = read_server_frame(
        first_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained first frame"),
    );
    let second_patched = read_server_frame(
        second_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained second frame"),
    );

    assert!(first_patched.cells().any(|cell| cell.symbol == "Z"));
    assert!(second_patched.cells().any(|cell| cell.symbol == "Z"));
}

#[tokio::test]
async fn retained_pty_update_survives_clipped_mirror_client() {
    let (mut server, active_rx, pane_id) = retained_test_server_with_size(b"aaaa", (120, 40));
    let (mirror_tx, _mirror_control_rx, mirror_rx) = test_client_writer();
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(mirror_tx),
        ),
    );

    server.render_and_stream();
    let active_initial = read_server_frame(
        active_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial active frame"),
    );
    let mirror_initial = read_server_frame(
        mirror_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial mirror frame"),
    );
    assert_eq!((active_initial.width, active_initial.height), (120, 40));
    assert_eq!((mirror_initial.width, mirror_initial.height), (80, 24));

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");

    assert!(
        server.render_retained_pty_update_and_stream(),
        "clipped mirror baseline must not force retained fallback"
    );
    let active_patched = read_server_frame(
        active_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("active retained frame"),
    );
    let mirror_patched = read_server_frame(
        mirror_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("mirror retained frame"),
    );

    assert_eq!((active_patched.width, active_patched.height), (120, 40));
    assert_eq!((mirror_patched.width, mirror_patched.height), (80, 24));
    assert!(active_patched.cells().any(|cell| cell.symbol == "Z"));
    assert!(mirror_patched.cells().any(|cell| cell.symbol == "Z"));
}

#[tokio::test]
async fn retained_pty_update_sends_active_first_for_latency_critical_client() {
    let (mut server, first_rx, pane_id) = retained_test_server(b"aaaa");
    let (second_tx, _second_control_rx, second_rx) = test_client_writer();
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(second_tx),
        ),
    );

    server.render_and_stream();
    let _ = first_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial first frame");
    let _ = second_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial second frame");

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");
    server.latency_critical_client_id = Some(1);

    assert!(server.render_retained_pty_update_and_stream());
    let first_frame = read_server_frame(
        first_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("active retained frame"),
    );
    assert!(first_frame.cells().any(|cell| cell.symbol == "Z"));
    let second_frame = read_server_frame(
        second_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("mirror retained frame"),
    );
    assert!(second_frame.cells().any(|cell| cell.symbol == "Z"));
    assert!(server.latency_critical_client_id.is_none());
}

#[tokio::test]
async fn retained_pty_update_declines_while_toast_is_visible() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
    server.app.state.toast = Some(crate::app::state::ToastNotification {
        kind: crate::app::state::ToastKind::NeedsAttention,
        title: "pi needs attention".to_owned(),
        context: "background · 2".to_owned(),
        target: None,
    });
    server.render_and_stream();
    let initial = read_server_frame(
        client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial frame"),
    );
    assert!(
        frame_text(&initial).contains("pi needs attention"),
        "expected initial full frame to include toast text"
    );

    let toast_row = server.app.state.view.toast_hit_area.y;
    let inner_rect = server.app.state.view.pane_infos[0].inner_rect;
    let pane_row = toast_row
        .checked_sub(inner_rect.y)
        .expect("toast should overlap the pane")
        + 1;
    assert!(pane_row <= inner_rect.height);
    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(format!("\x1b[{pane_row};1Hzzzz").as_bytes());

    assert!(!server.render_retained_pty_update_and_stream());
    assert!(
        client_rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "retained path should not stream a frame that can overwrite toast cells"
    );
}

#[tokio::test]
async fn retained_pty_update_matches_full_render_frame() {
    let _session_env = default_session_env_guard();
    let initial = b"\x1b[6 qleft \xe4\xb8\xad";
    let update = b"\r\x1b[44mZ\x1b[0m";
    let (mut retained_server, retained_rx, retained_pane_id) = retained_test_server(initial);
    let (mut full_server, full_rx, full_pane_id) = retained_test_server(initial);

    retained_server.render_and_stream();
    let _ = retained_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial retained baseline");
    full_server.render_and_stream();
    let _ = full_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial full baseline");

    retained_server
        .app
        .state
        .runtime_for_pane_in_session_at(&retained_server.app.terminal_runtimes, 0, retained_pane_id)
        .expect("retained runtime")
        .test_process_pty_bytes(update);
    full_server
        .app
        .state
        .runtime_for_pane_in_session_at(&full_server.app.terminal_runtimes, 0, full_pane_id)
        .expect("full runtime")
        .test_process_pty_bytes(update);

    assert!(retained_server.render_retained_pty_update_and_stream());
    full_server.render_and_stream();

    let retained_frame = read_server_frame(
        retained_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained frame"),
    );
    let full_frame = read_server_frame(
        full_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("full frame"),
    );
    assert_frame_data_eq(&retained_frame, &full_frame);
}

#[tokio::test]
async fn retained_pty_update_streams_cursor_only_change() {
    let _session_env = default_session_env_guard();
    let initial = b"abcd";
    let update = b"\x1b[D";
    let (mut retained_server, retained_rx, retained_pane_id) = retained_test_server(initial);
    let (mut full_server, full_rx, full_pane_id) = retained_test_server(initial);

    retained_server.render_and_stream();
    let _ = retained_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial retained baseline");
    full_server.render_and_stream();
    let _ = full_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial full baseline");

    retained_server
        .app
        .state
        .runtime_for_pane_in_session_at(&retained_server.app.terminal_runtimes, 0, retained_pane_id)
        .expect("retained runtime")
        .test_process_pty_bytes(update);
    full_server
        .app
        .state
        .runtime_for_pane_in_session_at(&full_server.app.terminal_runtimes, 0, full_pane_id)
        .expect("full runtime")
        .test_process_pty_bytes(update);

    assert!(retained_server.render_retained_pty_update_and_stream());
    full_server.render_and_stream();

    let retained_frame = read_server_frame(
        retained_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained cursor frame"),
    );
    let full_frame = read_server_frame(
        full_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("full cursor frame"),
    );
    assert_frame_data_eq(&retained_frame, &full_frame);
}

#[tokio::test]
async fn retained_pty_update_declines_unsafe_mode_without_consuming_dirty_rows() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial frame");

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");

    server.app.state.mode = crate::app::Mode::Navigate;
    assert!(!server.render_retained_pty_update_and_stream());
    assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());

    server.app.state.mode = crate::app::Mode::Terminal;
    assert!(server.render_retained_pty_update_and_stream());
    let patched = read_server_frame(
        client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained frame after safe mode"),
    );
    assert!(patched.cells().any(|cell| cell.symbol == "Z"));
}

#[tokio::test]
async fn headless_full_render_clears_full_redraw_pending_for_future_retained_updates() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
    server.app.full_redraw_pending = true;

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("full redraw frame");
    assert!(!server.app.full_redraw_pending);

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");

    assert!(server.render_retained_pty_update_and_stream());
}

#[tokio::test]
async fn retained_pty_update_declines_when_patch_would_stale_hyperlinks() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"link");
    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial frame");
    let inner_rect = server.app.state.view.pane_infos[0].inner_rect;
    let mut frame = server
        .last_app_frame
        .as_ref()
        .expect("rendered app frame")
        .frame
        .as_ref()
        .clone();
    frame.hyperlinks = vec!["https://example.com".to_owned()];
    frame.cell_mut(inner_rect.x, inner_rect.y).hyperlink = Some(0);
    server.store_app_frame_snapshot(frame, ServerRenderDebug::default());

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rplain");

    assert!(!server.render_retained_pty_update_and_stream());
    assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());

    server.render_and_stream();
    let full = read_server_frame(
        client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("full frame after hyperlink overwrite"),
    );
    assert!(
        full.cells().all(|cell| cell.hyperlink.is_none()),
        "full render should clear overwritten hyperlink cells"
    );
}

#[tokio::test]
async fn output_under_a_popup_is_never_patched_over_it() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"under");
    let popup = crate::layout::PaneId::alloc();
    let session = &mut server.app.state.sessions[0];
    session.tabs[0].popup_panes.insert(
        popup,
        crate::workspace::PopupPaneState {
            geometry: crate::workspace::PopupGeometry::default(),
            previous_focus: Some(pane_id),
        },
    );
    session.insert_test_runtime(
        popup,
        crate::terminal::TerminalRuntime::test_with_screen_bytes(60, 12, b"popup"),
    );
    session.tabs[0].panes.insert(
        popup,
        crate::pane::PaneState::new(crate::terminal::TerminalId::alloc()),
    );
    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial frame");

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\x1b[12;1HZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ");

    assert!(!server.render_retained_pty_update_and_stream());
}

#[tokio::test]
async fn retained_pty_update_allows_kitty_enabled_empty_graphics_cache() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
    server.app.state.kitty_graphics_enabled = true;
    server.clients.get_mut(&1).unwrap().cell_size = crate::kitty_graphics::HostCellSize {
        width_px: 10,
        height_px: 20,
    };

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial frame");

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");

    assert!(server.render_retained_pty_update_and_stream());
    let retained = read_server_frame(
        client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained frame with kitty enabled"),
    );
    assert!(retained.cells().any(|cell| cell.symbol == "Z"));
}

#[tokio::test]
async fn retained_pty_update_declines_when_graphics_cache_has_content() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
    server.app.state.kitty_graphics_enabled = true;
    let client = server.clients.get_mut(&1).unwrap();
    client.cell_size = crate::kitty_graphics::HostCellSize {
        width_px: 10,
        height_px: 20,
    };

    server.render_and_stream();
    let _ = client_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("initial frame");
    server
        .clients
        .get_mut(&1)
        .unwrap()
        .graphics_cache
        .test_mark_non_empty();

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");

    assert!(!server.render_retained_pty_update_and_stream());
    assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
}

#[tokio::test]
async fn full_redraw_pending_clears_after_latest_slot_publish() {
    let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
    server
        .clients
        .get(&1)
        .unwrap()
        .writer
        .as_ref()
        .unwrap()
        .render
        .publish(blank_render_job())
        .expect("pre-fill render queue");
    server.app.full_redraw_pending = true;

    server.render_and_stream();

    assert!(!server.app.full_redraw_pending);
    let _ = recv_server_frame_within(&client_rx, Duration::from_millis(100), "full redraw frame");

    let runtime = server
        .app
        .state
        .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
        .expect("runtime");
    runtime.test_process_pty_bytes(b"\rZ");

    assert!(server.render_retained_pty_update_and_stream());
    assert!(matches!(
        read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()),
        ServerMessage::Frame(_)
    ));
}

#[test]
fn client_config_reload_request_refreshes_attached_clients() {
    let mut server = test_headless_server();
    let (client_tx, client_control_rx, _client_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(client_tx),
        ),
    );
    server.app.state.request_client_config_reload = true;

    server.drain_client_config_reload_request();

    match read_server_message(
        client_control_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("client config reload message"),
    ) {
        ServerMessage::ReloadClientConfig => {}
        other => panic!("expected ReloadClientConfig, got {other:?}"),
    }
    assert!(!server.app.state.request_client_config_reload);
}

#[test]
fn clipboard_write_targets_foreground_client_only() {
    let mut server = test_headless_server();
    let (background_tx, background_control_rx, _background_rx) = test_client_writer();
    let (foreground_tx, foreground_control_rx, _foreground_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(background_tx),
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(foreground_tx),
        ),
    );
    server.foreground_client_id = Some(2);
    server.sync_foreground_client_state();

    let changed = server.handle_internal_event_with_forwarding(AppEvent::ClipboardWrite {
        content: b"test".to_vec(),
    });

    assert!(changed);
    assert_eq!(
        server
            .app
            .state
            .copy_feedback
            .as_ref()
            .map(|feedback| feedback.message.as_str()),
        Some("copied to clipboard")
    );
    match read_server_message(
        foreground_control_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("foreground clipboard message"),
    ) {
        ServerMessage::Clipboard { data } => assert_eq!(data, "dGVzdA=="),
        other => panic!("expected clipboard message, got {other:?}"),
    }
    assert!(
        background_control_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err(),
        "background client should not receive clipboard writes"
    );
    let copied = server.app.state.paste_buffers.get(None).expect("buffer");
    assert_eq!(copied.text, "test");
}

#[tokio::test]
async fn a_host_appearance_change_reaches_programs_after_its_colors() {
    let mut server = test_headless_server();
    let (writer, control_rx, _render_rx) = test_client_writer();
    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(writer),
        ),
    );
    server.foreground_client_id = Some(1);
    let (asked, mut asked_rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
    asked.test_process_pty_bytes(b"\x1b[?2031h");
    let (other, mut other_rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
    for runtime in [asked, other] {
        server
            .app
            .terminal_runtimes
            .insert(crate::terminal::TerminalId::alloc(), runtime);
    }
    let mut input = |bytes: &[u8]| {
        let events = crate::raw_input::parse_raw_input_bytes(bytes);
        server.update_client_host_theme_from_events(1, &events);
    };

    input(b"\x1b]11;rgb:00/00/00\x1b\\");
    assert_eq!(&asked_rx.try_recv().unwrap()[..], b"\x1b[?997;1n");
    input(b"\x1b[?997;2n");
    assert!(asked_rx.try_recv().is_err());
    assert_eq!(
        read_server_message(control_rx.recv().unwrap()),
        ServerMessage::QueryHostColors
    );
    input(b"\x1b]11;rgb:ff/ff/ff\x1b\\");
    assert_eq!(&asked_rx.try_recv().unwrap()[..], b"\x1b[?997;2n");
    assert!(other_rx.try_recv().is_err());
}

#[tokio::test]
async fn clients_hear_bells_and_follow_the_focused_pane() {
    let mut server = test_headless_server();
    let mut receivers = Vec::new();
    for client_id in [1, 2] {
        let (writer, control_rx, _) = test_client_writer();
        receivers.push(control_rx);
        server.clients.insert(
            client_id,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                client_id,
                RenderEncoding::SemanticFrame,
                Some(writer),
            ),
        );
    }
    server.foreground_client_id = Some(2);
    let mut workspace = crate::workspace::Workspace::test_new("test");
    let pane_id = workspace.tabs[0].root_pane;
    let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"");
    runtime.test_process_pty_bytes(b"\x1b[>8u\x1b]9;4;1;30\x1b\\");
    workspace.test_runtimes.insert(pane_id, runtime);
    server.app.state.sessions = vec![workspace];
    server.app.state.active_session = Some(0);
    server.app.state.mode = crate::app::Mode::Terminal;
    let received = |server: &mut HeadlessServer| {
        server.stream_host_state();
        receivers
            .iter()
            .map(|rx| {
                std::iter::from_fn(|| rx.recv_timeout(Duration::ZERO).ok())
                    .map(read_server_message)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };

    let bell = AppEvent::PaneAlert {
        pane_id,
        alert: PaneAlert::Bell,
    };
    server.handle_internal_event_with_forwarding(bell);
    let shown = server.app.focused_host_state();
    assert!(shown.all_keys && shown.progress.is_some());
    assert_eq!(
        received(&mut server),
        [
            vec![ServerMessage::HostState(shown)],
            vec![ServerMessage::Bell, ServerMessage::HostState(shown)]
        ]
    );
    assert_eq!(received(&mut server), [vec![], vec![]]);

    server.clients.get_mut(&1).unwrap().read_only = true;
    let watched = crate::host_state::HostState {
        all_keys: false,
        ..shown
    };
    assert_eq!(
        received(&mut server),
        [vec![ServerMessage::HostState(watched)], vec![]]
    );

    server.app.state.sessions[0].test_runtimes.clear();
    let cleared = || vec![ServerMessage::HostState(Default::default())];
    assert_eq!(received(&mut server), [cleared(), cleared()]);
}

#[test]
fn clipboard_write_without_foreground_client_does_not_show_feedback() {
    let mut server = test_headless_server();
    server.foreground_client_id = None;

    let changed = server.handle_internal_event_with_forwarding(AppEvent::ClipboardWrite {
        content: b"test".to_vec(),
    });

    assert!(changed);
    assert!(
        server.app.state.copy_feedback.is_none(),
        "clipboard feedback should only show when a foreground client can receive the write"
    );
}

#[test]
fn clipboard_write_failed_foreground_send_does_not_show_feedback() {
    let mut server = test_headless_server();
    let (foreground_tx, foreground_control_rx, _foreground_rx) = test_client_writer();
    drop(foreground_control_rx);

    server.clients.insert(
        1,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(foreground_tx),
        ),
    );
    server.foreground_client_id = Some(1);

    let changed = server.handle_internal_event_with_forwarding(AppEvent::ClipboardWrite {
        content: b"test".to_vec(),
    });

    assert!(changed);
    assert!(
        server.app.state.copy_feedback.is_none(),
        "clipboard feedback should only show after the foreground client receives the write"
    );
    assert!(
        !server.clients.contains_key(&1),
        "failed targeted send should remove the broken foreground client"
    );
}

#[test]
fn client_local_notifications_target_foreground_client_only() {
    let mut server = test_headless_server();
    let (background_tx, background_control_rx, _background_rx) = test_client_writer();
    let (foreground_tx, foreground_control_rx, _foreground_rx) = test_client_writer();

    server.clients.insert(
        1,
        ClientConnection::new(
            (120, 40),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            1,
            RenderEncoding::SemanticFrame,
            Some(background_tx),
        ),
    );
    server.clients.insert(
        2,
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(foreground_tx),
        ),
    );
    server.foreground_client_id = Some(2);
    server.sync_foreground_client_state();

    assert!(server.send_to_foreground_client(ServerMessage::Notify {
        kind: protocol::NotifyKind::Toast,
        message: "pi finished: workspace 1".to_string(),
    }));

    match read_server_message(
        foreground_control_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("foreground toast message"),
    ) {
        ServerMessage::Notify { kind, message } => {
            assert_eq!(kind, protocol::NotifyKind::Toast);
            assert_eq!(message, "pi finished: workspace 1");
        }
        other => panic!("expected toast notify, got {other:?}"),
    }
    assert!(
        background_control_rx
            .recv_timeout(Duration::from_millis(50))
            .is_err(),
        "background client should not receive client-local notifications"
    );
}

/// Verify that no direct calls to `self.app.handle_internal_event`
/// exist outside of `handle_internal_event_with_forwarding` in this
/// module. This ensures the forwarding bypass cannot be reintroduced.
///
/// The search pattern looks for `handle_internal_event` calls that
/// are NOT inside the `handle_internal_event_with_forwarding` method.
#[test]
fn no_handle_internal_event_bypass_in_module() {
    let source = include_str!("../headless.rs");

    // Find all lines containing handle_internal_event
    let mut bypass_lines: Vec<String> = Vec::new();
    let mut inside_forwarding_method = false;
    let mut forwarding_method_brace_depth = 0u32;

    for (i, line) in source.lines().enumerate() {
        let line_num = i + 1;

        // Track when we're inside handle_internal_event_with_forwarding
        if line.contains("fn handle_internal_event_with_forwarding") {
            inside_forwarding_method = true;
            forwarding_method_brace_depth = 0;
        }

        if inside_forwarding_method {
            // Count braces to track when we exit the method
            for ch in line.chars() {
                match ch {
                    '{' => forwarding_method_brace_depth += 1,
                    '}' => {
                        forwarding_method_brace_depth =
                            forwarding_method_brace_depth.saturating_sub(1);
                        if forwarding_method_brace_depth == 0 {
                            inside_forwarding_method = false;
                        }
                    }
                    _ => {}
                }
            }
        } else if line.contains("self.app.handle_internal_event(")
            && !line.trim().starts_with("///")
            && !line.contains("contains(")
        {
            // Direct call to handle_internal_event outside the forwarding method
            bypass_lines.push(format!("line {}: {}", line_num, line.trim()));
        }
    }

    assert!(
        bypass_lines.is_empty(),
        "Found direct calls to self.app.handle_internal_event outside \
             handle_internal_event_with_forwarding (bypass risk):\n  {}",
        bypass_lines.join("\n  ")
    );
}
