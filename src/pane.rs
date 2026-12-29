use std::cell::Cell;
use std::io;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering},
    Arc, Mutex,
};

use bytes::Bytes;
use portable_pty::CommandBuilder;
#[cfg(test)]
use portable_pty::{native_pty_system, PtySize};
use ratatui::{layout::Rect, Frame};
#[cfg(test)]
use tokio::sync::watch;
use tokio::sync::{mpsc, Notify};
use tracing::{debug, error, warn};

use crate::api::schema::{ReadFormat, ReadSource};
use crate::events::AppEvent;
use crate::layout::PaneId;
#[cfg(unix)]
use crate::pty::actor::{
    PtyAppResponseTiming, PtyDebugTimings, PtyIoActor, PtyIoActorConfig, PtyIoActorHandle,
    PtyReadResult,
};
use crate::render_signal::RenderSignal;

mod compression;
mod effects;
mod environment;
mod foreground;
mod input;
mod kitty_keyboard;
mod kitty_notification;
mod osc;
mod render_hold;
mod reported_cwd;
mod shutdown;
mod state;
mod terminal;

pub(crate) use self::effects::PaneAlert;
pub(crate) use self::environment::resolve_pane_term;
use self::environment::{apply_pane_terminal_env, normalized_pane_term};
use self::render_hold::HoldWatch;
pub(crate) use self::shutdown::wait_for_pane_shutdowns;
pub(crate) use self::terminal::{
    DrawnDetails, PinnedRows, TerminalDirtyPatch, TerminalDirtyPatchOutcome,
};
use self::terminal::{GhosttyPaneTerminal, PaneTerminal};
pub use self::{
    state::PaneState,
    terminal::{InputState, ScrollMetrics, TerminalCursorState},
};

const PANE_TERM: &str = crate::config::DEFAULT_TERMINAL_TERM;
const CHILD_WATCHER_STACK_BYTES: usize = 256 * 1024;
/// Asks the main loop to show one pane's new output.
#[derive(Clone)]
struct RenderRequester {
    pane_id: PaneId,
    signal: Arc<RenderSignal>,
    notify: Arc<Notify>,
}

impl RenderRequester {
    fn request(&self) {
        if self.signal.request_pane(self.pane_id) {
            self.notify.notify_one();
        }
    }
}

/// Handles output on the thread that reads the PTY.
fn pty_read_handler(
    pane_id: PaneId,
    terminal: Arc<PaneTerminal>,
    child_pid: Arc<AtomicU32>,
    response_writer: mpsc::Sender<Bytes>,
    events: mpsc::Sender<AppEvent>,
    render: RenderRequester,
) -> impl FnMut(&[u8]) -> PtyReadResult + Send + 'static {
    let rt = tokio::runtime::Handle::current();
    move |bytes| {
        let shell_pid = child_pid.load(Ordering::Acquire);
        let result = terminal.process_pty_bytes(pane_id, shell_pid, bytes, &response_writer);
        if result.request_render {
            render.request();
        }
        if let Some(delay) = result.render_delay {
            let render = render.clone();
            rt.spawn(async move {
                tokio::time::sleep(delay).await;
                render.request();
            });
        }
        if result.watch_render_hold {
            let (render, terminal) = (render.clone(), terminal.clone());
            rt.spawn(async move {
                loop {
                    match terminal.watch_render_hold() {
                        HoldWatch::Wait(left) => tokio::time::sleep(left).await,
                        HoldWatch::Expired => break render.request(),
                        HoldWatch::Ended => break,
                    }
                }
            });
        }
        for alert in result.alerts {
            if let Err(err) = events.try_send(AppEvent::PaneAlert { pane_id, alert }) {
                debug!(pane = pane_id.raw(), %err, "dropped an alert");
            }
        }
        for content in result.clipboard_writes {
            if let Err(err) = events.try_send(AppEvent::ClipboardWrite { content }) {
                warn!(
                    pane = pane_id.raw(),
                    err = %err,
                    "failed to queue OSC 52 clipboard write"
                );
            }
        }
        PtyReadResult {
            terminal_responses: result.terminal_responses,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct SpawnInitialState<'a> {
    history_ansi: Option<&'a str>,
}

fn usable_process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    crate::platform::process_cwd(pid).filter(|cwd| cwd.is_absolute() && cwd.is_dir())
}

fn foreground_member_cwd_different_from_shell(
    shell_pid: u32,
    shell_cwd: Option<&std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let job = crate::platform::foreground_job_members(shell_pid)?;
    for process in job.processes {
        if process.pid == shell_pid {
            continue;
        }
        let Some(cwd) = usable_process_cwd(process.pid) else {
            continue;
        };
        if shell_cwd != Some(&cwd) {
            return Some(cwd);
        }
    }
    None
}

fn process_display_name(process: &crate::platform::ForegroundProcess) -> Option<String> {
    process
        .argv0
        .as_deref()
        .or_else(|| {
            process
                .argv
                .as_ref()
                .and_then(|argv| argv.first().map(String::as_str))
        })
        .map(|value| {
            Path::new(value)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(value)
                .trim_start_matches('-')
                .to_string()
        })
        .filter(|name| !name.is_empty())
        .or_else(|| (!process.name.is_empty()).then(|| process.name.clone()))
}

fn foreground_process_name(shell_pid: u32) -> Option<String> {
    let job = crate::platform::foreground_job(shell_pid)?;
    job.processes
        .iter()
        .find(|process| process.pid != shell_pid)
        .and_then(process_display_name)
        .or_else(|| job.processes.iter().find_map(process_display_name))
}

pub(crate) fn foreground_process_argv(shell_pid: u32) -> Option<Vec<String>> {
    let leader = crate::platform::foreground_job(shell_pid)?;
    select_foreground_process_argv(shell_pid, &leader).or_else(|| {
        // A shell without job control keeps its child in its own group, and a
        // leader can lack a readable command line.
        let members = crate::platform::foreground_job_members(shell_pid)?;
        select_foreground_process_argv(shell_pid, &members)
    })
}

fn select_foreground_process_argv(
    shell_pid: u32,
    job: &crate::platform::ForegroundJob,
) -> Option<Vec<String>> {
    job.processes
        .iter()
        .filter(|process| process.pid != shell_pid)
        .find(|process| process.pid == job.process_group_id && process.argv.is_some())
        .and_then(|process| process.argv.clone())
        .or_else(|| {
            job.processes
                .iter()
                .filter(|process| process.pid != shell_pid)
                .find_map(|process| process.argv.clone())
        })
        .filter(|argv| !argv.is_empty())
}

fn spawn_basic_detection_task(
    pane_id: PaneId,
    child_pid: Arc<AtomicU32>,
    terminal: Arc<PaneTerminal>,
    state_events: mpsc::Sender<AppEvent>,
) -> tokio::task::AbortHandle {
    let _ = (pane_id, child_pid, terminal, state_events);
    tokio::spawn(async {}).abort_handle()
}

// ---------------------------------------------------------------------------
// PaneRuntime — PTY, parser, channels, background tasks
// ---------------------------------------------------------------------------

/// PTY runtime for a pane. Owns the terminal, I/O channels, and background tasks.
/// Dropping this shuts down all background tasks and closes the PTY.
pub struct PaneRuntime {
    pane_id: PaneId,
    terminal: Arc<PaneTerminal>,
    io: PaneRuntimeIo,
    current_size: Cell<(u16, u16, u32, u32)>,
    child_pid: Arc<AtomicU32>,
    foreground_process_name: foreground::ForegroundProcessName,
    child_wait_completed: Option<Arc<AtomicBool>>,
    kitty_keyboard_flags: Arc<AtomicU16>,
    #[cfg(unix)]
    handoff_input_state: Option<InputState>,
    #[cfg(unix)]
    pty_debug_timings: Arc<Mutex<PtyDebugTimings>>,
    preserve_processes_on_drop: bool,
    // Task handles for deterministic shutdown
    detect_handle: tokio::task::AbortHandle,
}

/// Scrollback and screen of a pane, readable from any thread.
pub struct PaneHistorySource(Arc<PaneTerminal>);

impl PaneHistorySource {
    pub fn read(&self) -> Option<String> {
        let ansi = self.0.recent_unwrapped_ansi(usize::MAX);
        (!ansi.trim().is_empty()).then_some(ansi)
    }

    pub(crate) fn content_revision(&self) -> u64 {
        self.0.content_revision()
    }

    pub(crate) fn pin_rows(&self) -> Option<PinnedRows> {
        self.0.pin_rows()
    }

    pub(crate) fn total_rows(&self) -> usize {
        self.0.scroll_metrics().map_or(0, |metrics| {
            metrics.max_offset_from_bottom + metrics.viewport_rows
        })
    }

    /// Text or ANSI of the screen or of the last `lines` rows.
    pub(crate) fn read_pane(&self, source: ReadSource, format: ReadFormat, lines: usize) -> String {
        match (format, source) {
            (ReadFormat::Text, ReadSource::Visible) => self.0.visible_text(),
            (ReadFormat::Text, ReadSource::Recent) => self.0.recent_text(lines),
            (ReadFormat::Text, ReadSource::RecentUnwrapped) => self.0.recent_unwrapped_text(lines),
            (ReadFormat::Ansi, ReadSource::Visible) => self.0.visible_ansi(),
            (ReadFormat::Ansi, ReadSource::Recent) => self.0.recent_ansi(lines),
            (ReadFormat::Ansi, ReadSource::RecentUnwrapped) => self.0.recent_unwrapped_ansi(lines),
        }
    }
}

enum PaneRuntimeIo {
    #[cfg(unix)]
    Actor(PtyIoActorHandle),
    #[cfg(test)]
    TestChannel {
        sender: mpsc::Sender<Bytes>,
        resize_tx: watch::Sender<(u16, u16, u32, u32)>,
    },
}

impl PaneRuntimeIo {
    fn shutdown(&self) {
        match self {
            #[cfg(unix)]
            PaneRuntimeIo::Actor(actor) => actor.shutdown(),
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { .. } => {}
        }
    }

    #[cfg(unix)]
    fn duplicate_handoff_fd(&self) -> std::io::Result<std::os::fd::OwnedFd> {
        match self {
            PaneRuntimeIo::Actor(actor) => actor.duplicate_for_handoff(),
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { .. } => {
                Err(std::io::Error::other("test runtime has no PTY master fd"))
            }
        }
    }

    #[cfg(unix)]
    fn foreground_process_group_id(&self) -> Option<u32> {
        match self {
            PaneRuntimeIo::Actor(actor) => actor.foreground_process_group_id(),
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { .. } => None,
        }
    }

    #[cfg(unix)]
    fn start_handoff(&self) -> std::io::Result<crate::pty::actor::HandoffStart> {
        match self {
            PaneRuntimeIo::Actor(actor) => actor.start_handoff(),
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { .. } => Ok(crate::pty::actor::HandoffStart::finished()),
        }
    }

    #[cfg(unix)]
    fn set_handoff_paused(&self, paused: bool) -> std::io::Result<()> {
        match self {
            PaneRuntimeIo::Actor(actor) => {
                if paused {
                    actor.begin_handoff(std::time::Duration::from_secs(1))
                } else {
                    actor.rollback_handoff()
                }
            }
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { .. } => Ok(()),
        }
    }

    #[cfg(unix)]
    fn release_after_commit(&self) -> std::io::Result<()> {
        match self {
            PaneRuntimeIo::Actor(actor) => actor.release_after_commit(),
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { .. } => Ok(()),
        }
    }

    fn resize(
        &self,
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        terminal_responses: Vec<Bytes>,
    ) {
        match self {
            #[cfg(unix)]
            PaneRuntimeIo::Actor(actor) => {
                actor.resize(
                    rows,
                    cols,
                    cell_width_px,
                    cell_height_px,
                    terminal_responses,
                );
            }
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { resize_tx, .. } => {
                let _ = resize_tx.send((rows, cols, cell_width_px, cell_height_px));
            }
        }
    }

    fn nudge_child_redraw_after_handoff(
        &self,
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) {
        match self {
            #[cfg(unix)]
            PaneRuntimeIo::Actor(actor) => {
                actor.nudge_child_redraw_after_handoff(rows, cols, cell_width_px, cell_height_px);
            }
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { .. } => {}
        }
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), mpsc::error::SendError<Bytes>> {
        match self {
            #[cfg(unix)]
            PaneRuntimeIo::Actor(actor) => actor.write_user_input(bytes).await,
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { sender, .. } => sender.send(bytes).await,
        }
    }

    fn try_send_bytes(&self, bytes: Bytes) -> Result<(), mpsc::error::TrySendError<Bytes>> {
        match self {
            #[cfg(unix)]
            PaneRuntimeIo::Actor(actor) => actor.try_write_user_input(bytes),
            #[cfg(test)]
            PaneRuntimeIo::TestChannel { sender, .. } => sender.try_send(bytes),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelRouting {
    HostScroll,
    MouseReport,
    AlternateScroll,
}

impl Drop for PaneRuntime {
    fn drop(&mut self) {
        // Abort detection task immediately and terminate the owned session.
        // The PTY actor shuts down before the process/session policy runs.
        self.detect_handle.abort();
        self.io.shutdown();
        if !self.preserve_processes_on_drop {
            shutdown::terminate_pane_processes(
                self.pane_id,
                self.child_pid.load(Ordering::Acquire),
                self.child_wait_completed.clone(),
            );
        }
    }
}

fn pane_shell(configured_shell: &str) -> String {
    pane_shell_from(configured_shell, std::env::var("SHELL").ok())
}

fn pane_shell_from(configured_shell: &str, env_shell: Option<String>) -> String {
    let configured_shell = configured_shell.trim();
    if !configured_shell.is_empty() {
        return configured_shell.to_string();
    }

    env_shell
        .map(|shell| shell.trim().to_string())
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".into())
}

#[derive(Clone, Copy)]
pub(crate) struct PaneShellConfig<'a> {
    pub(crate) default_shell: &'a str,
    pub(crate) mode: crate::config::ShellModeConfig,
    pub(crate) term: &'a str,
}

pub(crate) struct PaneCommandConfig<'a> {
    pub(crate) command: &'a str,
    pub(crate) extra_env: &'a [(String, String)],
    pub(crate) term: &'a str,
}

impl<'a> PaneCommandConfig<'a> {
    pub(crate) fn new(command: &'a str, extra_env: &'a [(String, String)], term: &'a str) -> Self {
        Self {
            command,
            extra_env,
            term,
        }
    }
}

impl<'a> PaneShellConfig<'a> {
    pub(crate) fn new(default_shell: &'a str, mode: crate::config::ShellModeConfig) -> Self {
        Self {
            default_shell,
            mode,
            term: PANE_TERM,
        }
    }

    pub(crate) fn with_term(mut self, term: &'a str) -> Self {
        self.term = term;
        self
    }

    pub(crate) fn pane_term(self) -> &'a str {
        normalized_pane_term(self.term)
    }
}

fn shell_mode_uses_login_shell(
    mode: crate::config::ShellModeConfig,
    target_is_macos: bool,
) -> bool {
    match mode {
        crate::config::ShellModeConfig::Auto => target_is_macos,
        crate::config::ShellModeConfig::Login => true,
        crate::config::ShellModeConfig::NonLogin => false,
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_shell_for_login_mode(shell: &str) -> io::Result<String> {
    if shell.contains(std::path::MAIN_SEPARATOR) {
        let path = Path::new(shell);
        return is_executable_file(path)
            .then(|| shell.to_string())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("login shell {shell:?} is not executable"),
                )
            });
    }

    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(shell))
                .find(|candidate| is_executable_file(candidate))
        })
        .and_then(|path| path.into_os_string().into_string().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("login shell {shell:?} was not found on PATH"),
            )
        })
}

fn pane_shell_command_builder_for_target(
    shell_config: PaneShellConfig<'_>,
    target_is_macos: bool,
) -> io::Result<CommandBuilder> {
    let shell = pane_shell(shell_config.default_shell);
    if shell_mode_uses_login_shell(shell_config.mode, target_is_macos) {
        let mut cmd = CommandBuilder::new_default_prog();
        cmd.env("SHELL", resolve_shell_for_login_mode(&shell)?);
        Ok(cmd)
    } else {
        Ok(CommandBuilder::new(&shell))
    }
}

fn pane_shell_command_builder(shell_config: PaneShellConfig<'_>) -> io::Result<CommandBuilder> {
    pane_shell_command_builder_for_target(shell_config, cfg!(target_os = "macos"))
}

/// Shells that catch the signal exit with the conventional code instead.
fn exit_was_interrupted(status: &portable_pty::ExitStatus) -> bool {
    status.signal().is_some() || exit_code_was_interrupted(status.exit_code())
}

fn exit_code_was_interrupted(code: u32) -> bool {
    const HANGUP_EXIT: u32 = 128 + libc::SIGHUP as u32;
    const TERMINATE_EXIT: u32 = 128 + libc::SIGTERM as u32;
    matches!(code, HANGUP_EXIT | TERMINATE_EXIT)
}

/// Reports the exit of a shell that another server started. A status nobody can
/// tell counts as interrupted, because losing a saved session is worse than
/// restoring a pane that the user closed.
fn watch_handed_off_shell(
    pane_id: PaneId,
    child_pid: u32,
    events: mpsc::Sender<AppEvent>,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name(format!("gmux-wait-{}", pane_id.raw()))
        .stack_size(CHILD_WATCHER_STACK_BYTES)
        .spawn(move || {
            let status = crate::platform::wait_for_process_exit(child_pid);
            crate::logging::pane_exited(pane_id.raw(), &format!("{status:?}"));
            let interrupted = status.is_none_or(|status| {
                !libc::WIFEXITED(status)
                    || exit_code_was_interrupted(libc::WEXITSTATUS(status) as u32)
            });
            let _ = events.blocking_send(AppEvent::PaneDied {
                pane_id,
                interrupted,
            });
        })?;
    Ok(())
}

impl PaneRuntime {
    pub fn shutdown(mut self) {
        self.preserve_processes_on_drop = false;
    }

    #[cfg(unix)]
    pub fn duplicate_handoff_fd(&self) -> std::io::Result<std::os::fd::OwnedFd> {
        self.io.duplicate_handoff_fd()
    }

    #[cfg(unix)]
    pub fn preserve_for_handoff(mut self) {
        if let Err(err) = self.io.release_after_commit() {
            warn!(
                pane = self.pane_id.raw(),
                err = %err,
                "failed to release PTY actor after handoff commit; dropping runtime will still close the actor handle"
            );
        }
        self.detect_handle.abort();
        self.preserve_processes_on_drop = true;
    }

    #[cfg(unix)]
    pub fn assume_handoff_ownership(&mut self) {
        self.preserve_processes_on_drop = false;
        if let Some(pid) = self.child_pid() {
            crate::platform::isolate_pane(pid);
        }
    }

    #[cfg(unix)]
    pub fn set_handoff_reader_paused(&self, paused: bool) {
        if let Err(err) = self.io.set_handoff_paused(paused) {
            warn!(
                pane = self.pane_id.raw(),
                err = %err,
                paused,
                "failed to update PTY actor handoff pause state"
            );
        }
    }

    #[cfg(unix)]
    pub(crate) fn start_handoff(&self) -> std::io::Result<crate::pty::actor::HandoffStart> {
        self.io.start_handoff()
    }

    #[cfg(unix)]
    pub fn handoff_runtime_state(
        &self,
        pane_id: u32,
    ) -> crate::handoff_runtime::HandoffRuntimeState {
        let child_pid = self.child_pid.load(Ordering::Acquire);
        let (rows, cols, cell_width_px, cell_height_px) = self.current_size.get();
        crate::handoff_runtime::HandoffRuntimeState {
            pane_id,
            child_pid,
            rows,
            cols,
            cell_width_px,
            cell_height_px,
            keyboard_protocol_flags: match self.keyboard_protocol() {
                crate::input::KeyboardProtocol::Legacy => 0,
                crate::input::KeyboardProtocol::Kitty { flags } => flags,
            },
            keyboard_protocol_ansi: self.terminal.kitty_keyboard_state_ansi(),
            input_state: self.input_state(),
            initial_history_ansi: None,
            initial_alternate_screen_ansi: None,
        }
    }

    /// Both screens with their complete scrollback. Only valid while the reader
    /// is paused for a handoff.
    #[cfg(unix)]
    pub fn handoff_screens(&self) -> std::io::Result<crate::server::handoff_screens::PaneScreens> {
        self.terminal.handoff_screens()
    }

    pub fn apply_host_terminal_theme(&self, theme: crate::terminal_theme::TerminalTheme) {
        self.terminal.apply_host_terminal_theme(theme);
    }

    pub fn spawn(
        pane_id: PaneId,
        rows: u16,
        cols: u16,
        cwd: std::path::PathBuf,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        shell_config: PaneShellConfig<'_>,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> std::io::Result<Self> {
        Self::spawn_with_initial_history(
            pane_id,
            rows,
            cols,
            cwd,
            scrollback_limit_bytes,
            host_terminal_theme,
            shell_config,
            None,
            events,
            render_notify,
            render_dirty,
        )
    }

    pub(crate) fn spawn_with_initial_history(
        pane_id: PaneId,
        rows: u16,
        cols: u16,
        cwd: std::path::PathBuf,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        shell_config: PaneShellConfig<'_>,
        initial_history_ansi: Option<&str>,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> std::io::Result<Self> {
        let mut cmd = pane_shell_command_builder(shell_config)?;
        cmd.cwd(cwd);
        cmd.env(crate::GMUX_ENV_VAR, crate::GMUX_ENV_VALUE);
        apply_pane_terminal_env(&mut cmd, shell_config.pane_term());
        Self::spawn_command_builder(
            pane_id,
            rows,
            cols,
            scrollback_limit_bytes,
            host_terminal_theme,
            events,
            render_notify,
            render_dirty,
            cmd,
            "failed to spawn shell",
            SpawnInitialState {
                history_ansi: initial_history_ansi,
            },
        )
    }

    pub fn spawn_shell_command(
        pane_id: PaneId,
        rows: u16,
        cols: u16,
        cwd: std::path::PathBuf,
        command_config: PaneCommandConfig<'_>,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> std::io::Result<Self> {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg(command_config.command);
        cmd.cwd(cwd);
        cmd.env(crate::GMUX_ENV_VAR, crate::GMUX_ENV_VALUE);
        apply_pane_terminal_env(&mut cmd, command_config.term);
        for (key, value) in command_config.extra_env {
            cmd.env(key, value);
        }
        Self::spawn_command_builder(
            pane_id,
            rows,
            cols,
            scrollback_limit_bytes,
            host_terminal_theme,
            events,
            render_notify,
            render_dirty,
            cmd,
            "failed to spawn command pane",
            SpawnInitialState::default(),
        )
    }

    pub fn spawn_argv_command(
        pane_id: PaneId,
        rows: u16,
        cols: u16,
        cwd: std::path::PathBuf,
        argv: &[String],
        term: &str,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> std::io::Result<Self> {
        Self::spawn_argv_command_with_initial_history(
            pane_id,
            (rows, cols),
            cwd,
            argv,
            term,
            scrollback_limit_bytes,
            host_terminal_theme,
            None,
            events,
            render_notify,
            render_dirty,
        )
    }

    pub fn spawn_argv_command_with_initial_history(
        pane_id: PaneId,
        size: (u16, u16),
        cwd: std::path::PathBuf,
        argv: &[String],
        term: &str,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        initial_history_ansi: Option<&str>,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> std::io::Result<Self> {
        let Some((program, args)) = argv.split_first() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "argv must not be empty",
            ));
        };
        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.cwd(cwd);
        cmd.env(crate::GMUX_ENV_VAR, crate::GMUX_ENV_VALUE);
        apply_pane_terminal_env(&mut cmd, term);
        Self::spawn_command_builder(
            pane_id,
            size.0,
            size.1,
            scrollback_limit_bytes,
            host_terminal_theme,
            events,
            render_notify,
            render_dirty,
            cmd,
            "failed to spawn argv command pane",
            SpawnInitialState {
                history_ansi: initial_history_ansi,
            },
        )
    }

    #[cfg(unix)]
    pub fn from_handoff_fd(
        import: crate::handoff_runtime::ImportedHandoffRuntime,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> std::io::Result<Self> {
        let crate::handoff_runtime::ImportedHandoffRuntime {
            master_fd,
            state,
            screens,
        } = import;
        let crate::handoff_runtime::HandoffRuntimeState {
            pane_id,
            child_pid,
            rows,
            cols,
            cell_width_px,
            cell_height_px,
            keyboard_protocol_flags,
            keyboard_protocol_ansi,
            input_state,
            initial_history_ansi,
            initial_alternate_screen_ansi,
        } = state;
        let pane_id = PaneId::from_raw(pane_id);
        let (response_tx, _response_rx) = mpsc::channel::<Bytes>(1);
        let mut terminal = crate::ghostty::Terminal::new(cols, rows, scrollback_limit_bytes)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        if crate::kitty_graphics::is_enabled() {
            terminal
                .enable_kitty_graphics()
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }
        let pane_terminal = GhosttyPaneTerminal::new(terminal, response_tx.clone())?;
        pane_terminal.apply_host_terminal_theme(host_terminal_theme);
        let (initial_history_ansi, initial_alternate_screen_ansi) = match screens {
            Some(screens) => {
                let screens = screens.read()?;
                if let Some(primary) = &screens.primary {
                    pane_terminal.seed_handoff_primary_screen(primary);
                }
                (None, screens.alternate)
            }
            None => (initial_history_ansi, initial_alternate_screen_ansi),
        };
        let handoff_input_state = input_state;
        if let Some(input_state) = input_state {
            pane_terminal.seed_handoff_input_state(input_state);
        }
        if let Some(ansi) = keyboard_protocol_ansi.as_deref() {
            pane_terminal.seed_keyboard_protocol_ansi(ansi);
        } else {
            pane_terminal.seed_keyboard_protocol_flags(keyboard_protocol_flags);
        }
        if let Some(ansi) = initial_history_ansi.as_deref() {
            pane_terminal.seed_history_ansi(ansi);
        }
        if let Some(ansi) = initial_alternate_screen_ansi.as_deref() {
            pane_terminal.seed_handoff_alternate_screen_ansi(ansi);
        }
        let terminal = Arc::new(PaneTerminal::new(pane_terminal));
        terminal.start_idle_compression();
        let shell_is_watched = child_pid != 0;
        if shell_is_watched {
            watch_handed_off_shell(pane_id, child_pid, events.clone())?;
        }
        let child_pid = Arc::new(AtomicU32::new(child_pid));
        let kitty_keyboard_flags = Arc::new(AtomicU16::new(keyboard_protocol_flags));
        let pty_debug_timings = Arc::new(Mutex::new(PtyDebugTimings::default()));

        let io = {
            let rt = tokio::runtime::Handle::current();
            let on_read = pty_read_handler(
                pane_id,
                terminal.clone(),
                child_pid.clone(),
                response_tx.clone(),
                events.clone(),
                RenderRequester {
                    pane_id,
                    signal: render_dirty,
                    notify: render_notify,
                },
            );
            let exit_events = events.clone();
            let on_reader_exit = Box::new(move || {
                if !shell_is_watched {
                    let _ = rt.block_on(exit_events.send(AppEvent::PaneDied {
                        pane_id,
                        interrupted: true,
                    }));
                }
                debug!(pane = pane_id.raw(), "handoff PTY actor exiting");
            });
            PaneRuntimeIo::Actor(PtyIoActor::spawn(PtyIoActorConfig {
                pane_id: pane_id.raw(),
                master_fd,
                initially_quiesced: true,
                debug_timings: pty_debug_timings.clone(),
                on_read: Box::new(on_read),
                on_reader_exit: Some(on_reader_exit),
            })?)
        };

        let detect_handle =
            spawn_basic_detection_task(pane_id, child_pid.clone(), terminal.clone(), events);

        Ok(Self {
            pane_id,
            terminal,
            io,
            current_size: Cell::new((rows, cols, cell_width_px, cell_height_px)),
            child_pid,
            foreground_process_name: Default::default(),
            child_wait_completed: None,
            kitty_keyboard_flags,
            handoff_input_state,
            pty_debug_timings,
            preserve_processes_on_drop: true,
            detect_handle,
        })
    }

    fn spawn_command_builder(
        pane_id: PaneId,
        rows: u16,
        cols: u16,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
        cmd: CommandBuilder,
        spawn_error_message: &'static str,
        initial_state: SpawnInitialState<'_>,
    ) -> std::io::Result<Self> {
        crate::logging::pane_spawn_started(pane_id.raw(), rows, cols, scrollback_limit_bytes);

        let (response_tx, _response_rx) = mpsc::channel::<Bytes>(1);
        let mut terminal = crate::ghostty::Terminal::new(cols, rows, scrollback_limit_bytes)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        if crate::kitty_graphics::is_enabled() {
            terminal
                .enable_kitty_graphics()
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }
        let pane_terminal = GhosttyPaneTerminal::new(terminal, response_tx.clone())?;
        pane_terminal.apply_host_terminal_theme(host_terminal_theme);
        if let Some(ansi) = initial_state.history_ansi {
            pane_terminal.seed_history_ansi(ansi);
        }
        let terminal = Arc::new(PaneTerminal::new(pane_terminal));
        terminal.start_idle_compression();
        let kitty_keyboard_flags = Arc::new(AtomicU16::new(0));
        let pty_debug_timings = Arc::new(Mutex::new(PtyDebugTimings::default()));

        let render = RenderRequester {
            pane_id,
            signal: render_dirty,
            notify: render_notify,
        };

        let spawned = crate::pty::backend::spawn_with_portable_pty(rows, cols, cmd)
            .inspect_err(|err| error!(pane = pane_id.raw(), err = %err, "{spawn_error_message}"))?;

        // --- Child watcher task ---
        let child_pid = Arc::new(AtomicU32::new(0));
        let child_wait_completed = Arc::new(AtomicBool::new(false));
        {
            let child_pid = child_pid.clone();
            let child_wait_completed = child_wait_completed.clone();
            let events = events.clone();
            let mut child = spawned.child;
            if let Some(pid) = child.process_id() {
                crate::platform::restore_child_nofile_limit(pid);
                child_pid.store(pid, Ordering::Release);
                crate::logging::pane_spawned(pane_id.raw(), pid);
                crate::platform::isolate_pane(pid);
            }
            let watch = move || {
                let interrupted = match child.wait() {
                    Ok(status) => {
                        let status_text = format!("{status:?}");
                        crate::logging::pane_exited(pane_id.raw(), &status_text);
                        exit_was_interrupted(&status)
                    }
                    Err(e) => {
                        crate::logging::pane_exit_failed(pane_id.raw(), &e.to_string());
                        false
                    }
                };
                child_wait_completed.store(true, Ordering::Release);
                // Use blocking send — PaneDied is critical, must not be dropped
                if let Err(e) = events.blocking_send(AppEvent::PaneDied {
                    pane_id,
                    interrupted,
                }) {
                    error!(pane = pane_id.raw(), err = %e, "failed to send PaneDied event");
                }
            };
            // Not a tokio blocking task: that pool is limited, and a pane that
            // got no slot would never be noticed to exit.
            std::thread::Builder::new()
                .name(format!("gmux-wait-{}", pane_id.raw()))
                .stack_size(CHILD_WATCHER_STACK_BYTES)
                .spawn(watch)?;
        }

        let io = {
            let on_read = pty_read_handler(
                pane_id,
                terminal.clone(),
                child_pid.clone(),
                response_tx.clone(),
                events.clone(),
                render.clone(),
            );
            PaneRuntimeIo::Actor(PtyIoActor::spawn(PtyIoActorConfig {
                pane_id: pane_id.raw(),
                master_fd: spawned.master_fd,
                initially_quiesced: false,
                debug_timings: pty_debug_timings.clone(),
                on_read: Box::new(on_read),
                on_reader_exit: None,
            })?)
        };

        let _ = (initial_state, events.clone());
        let theme_child_pid = child_pid.clone();
        let theme_terminal = terminal.clone();
        let detect_handle = tokio::spawn(async move {
            loop {
                let delay = if theme_terminal.has_transient_default_color_override() {
                    std::time::Duration::from_millis(50)
                } else {
                    std::time::Duration::from_millis(500)
                };
                tokio::time::sleep(delay).await;
                let pid = theme_child_pid.load(Ordering::Acquire);
                if pid > 0 && theme_terminal.maybe_restore_host_terminal_theme(pane_id, pid) {
                    render.request();
                }
            }
        })
        .abort_handle();

        Ok(Self {
            pane_id,
            terminal,
            io,
            current_size: Cell::new((rows, cols, 0, 0)),
            child_pid,
            foreground_process_name: Default::default(),
            child_wait_completed: Some(child_wait_completed),
            kitty_keyboard_flags,
            #[cfg(unix)]
            handoff_input_state: None,
            pty_debug_timings,
            preserve_processes_on_drop: false,
            detect_handle,
        })
    }

    pub(crate) fn current_size(&self) -> (u16, u16) {
        let (rows, cols, _, _) = self.current_size.get();
        (rows, cols)
    }

    /// Resize if the dimensions actually changed.
    pub fn resize(&self, rows: u16, cols: u16, cell_width_px: u32, cell_height_px: u32) {
        let rows = rows.max(2);
        let cols = cols.max(4);
        let size = (rows, cols, cell_width_px, cell_height_px);
        if self.current_size.get() == size {
            return;
        }
        self.current_size.set(size);
        let terminal_responses = self
            .terminal
            .resize(rows, cols, cell_width_px, cell_height_px);
        self.io.resize(
            rows,
            cols,
            cell_width_px,
            cell_height_px,
            terminal_responses,
        );
    }

    pub fn nudge_child_redraw_after_handoff(&self) {
        let (rows, cols, cell_width_px, cell_height_px) = self.current_size.get();
        self.io
            .nudge_child_redraw_after_handoff(rows, cols, cell_width_px, cell_height_px);
    }

    /// Scroll up by N lines (into scrollback history).
    pub fn scroll_up(&self, lines: usize) {
        self.terminal.scroll_up(lines);
    }

    /// Scroll down by N lines (toward live output).
    pub fn scroll_down(&self, lines: usize) {
        self.terminal.scroll_down(lines);
    }

    /// Reset scroll to live view (offset = 0).
    pub fn scroll_reset(&self) {
        self.terminal.scroll_reset();
    }

    /// Set scrollback offset measured from the live bottom of the terminal.
    pub fn set_scroll_offset_from_bottom(&self, lines: usize) {
        self.terminal.set_scroll_offset_from_bottom(lines);
    }

    pub fn scroll_metrics(&self) -> Option<ScrollMetrics> {
        self.terminal.scroll_metrics()
    }

    pub fn input_state(&self) -> Option<InputState> {
        self.terminal.input_state()
    }

    pub fn cursor_state(&self, area: Rect, show_cursor: bool) -> Option<TerminalCursorState> {
        if !show_cursor {
            return None;
        }
        let cursor = self.terminal.cursor_state()?;
        if cursor.x >= area.width || cursor.y >= area.height {
            return None;
        }
        Some(TerminalCursorState {
            x: area.x + cursor.x,
            y: area.y + cursor.y,
            visible: cursor.visible,
            shape: cursor.shape,
        })
    }

    #[cfg(test)]
    pub fn visible_text(&self) -> String {
        self.terminal.visible_text()
    }

    pub fn recent_text(&self, lines: usize) -> String {
        self.terminal.recent_text(lines)
    }

    pub fn recent_unwrapped_text(&self, lines: usize) -> String {
        self.terminal.recent_unwrapped_text(lines)
    }

    pub fn history_source(&self) -> PaneHistorySource {
        PaneHistorySource(self.terminal.clone())
    }

    pub fn child_pid(&self) -> Option<u32> {
        let pid = self.child_pid.load(Ordering::Acquire);
        (pid > 0).then_some(pid)
    }

    pub fn prompt_row(&self, row: usize, backward: bool) -> Option<usize> {
        self.terminal.prompt_row(row, backward)
    }

    pub fn extract_selection(&self, selection: &crate::selection::Selection) -> Option<String> {
        self.terminal.extract_selection(selection)
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, show_cursor: bool) {
        self.terminal.render(frame, area, show_cursor);
    }

    pub(crate) fn collect_dirty_patch(
        &self,
        area_width: u16,
        area_height: u16,
    ) -> TerminalDirtyPatchOutcome {
        self.terminal.collect_dirty_patch(area_width, area_height)
    }

    pub(crate) fn try_collect_dirty_patch(
        &self,
        area_width: u16,
        area_height: u16,
    ) -> Option<TerminalDirtyPatchOutcome> {
        self.terminal
            .try_collect_dirty_patch(area_width, area_height)
    }

    pub fn visible_hyperlinks(&self, area: Rect) -> Vec<((u16, u16), String, String)> {
        self.terminal.visible_hyperlinks(area)
    }

    pub(crate) fn take_drawn_details(&self) -> DrawnDetails {
        self.terminal.take_drawn_details()
    }

    pub fn kitty_image_placements_with_data_filter<F>(
        &self,
        needs_data: F,
    ) -> Vec<crate::ghostty::KittyImagePlacement>
    where
        F: FnMut(crate::ghostty::KittyImageDescriptor) -> bool,
    {
        self.terminal
            .kitty_image_placements_with_data_filter(needs_data)
    }

    pub fn keyboard_protocol(&self) -> crate::input::KeyboardProtocol {
        let fallback = crate::input::KeyboardProtocol::from_kitty_flags(
            self.kitty_keyboard_flags.load(Ordering::Relaxed),
        );
        self.terminal.keyboard_protocol(fallback)
    }

    pub fn encode_terminal_key(&self, key: crate::input::TerminalKey) -> Vec<u8> {
        self.terminal
            .encode_terminal_key(key, self.keyboard_protocol())
    }

    pub fn report_color_scheme(&self) {
        if let Some(report) = self.terminal.color_scheme_report() {
            if let Err(err) = self.try_send_bytes(Bytes::from_static(report)) {
                warn!(%err, "failed to report the color scheme to a pane");
            }
        }
    }

    pub fn host_state(&self) -> crate::host_state::HostState {
        self.terminal.host_state()
    }

    pub async fn send_bytes(&self, bytes: Bytes) -> Result<(), mpsc::error::SendError<Bytes>> {
        self.io.send_bytes(bytes).await
    }

    pub fn try_send_bytes(&self, bytes: Bytes) -> Result<(), mpsc::error::TrySendError<Bytes>> {
        self.io.try_send_bytes(bytes)
    }

    #[cfg(unix)]
    pub(crate) fn take_pty_app_response_timing(&self) -> Option<PtyAppResponseTiming> {
        self.pty_debug_timings
            .lock()
            .ok()
            .and_then(|mut timings| timings.take_app_response_timing())
    }

    /// What to send for pasted text, which depends on the mode of the program.
    pub fn paste_payload(&self, text: &str) -> String {
        if self
            .input_state()
            .is_some_and(|state| state.bracketed_paste)
        {
            crate::input::bracketed_paste(text)
        } else {
            // Enter sends a carriage return. Programs that read keys instead of
            // lines take a line feed for Ctrl+J.
            text.replace("\r\n", "\r").replace('\n', "\r")
        }
    }

    pub async fn send_paste(&self, text: String) -> Result<(), mpsc::error::SendError<Bytes>> {
        self.send_bytes(Bytes::from(self.paste_payload(&text)))
            .await
    }

    pub fn try_send_focus_event(&self, event: crate::ghostty::FocusEvent) -> bool {
        if !self
            .input_state()
            .map(|state| state.focus_reporting)
            .unwrap_or(false)
        {
            return false;
        }

        let Ok(bytes) = crate::ghostty::encode_focus(event) else {
            return false;
        };
        if let Err(err) = self.try_send_bytes(Bytes::from(bytes)) {
            warn!(err = %err, ?event, "failed to forward pane focus event");
        }
        true
    }

    pub fn wheel_routing(&self) -> Option<WheelRouting> {
        let input_state = self.input_state()?;
        Some(if input_state.mouse_reporting_enabled() {
            WheelRouting::MouseReport
        } else if input_state.alternate_screen && input_state.mouse_alternate_scroll {
            WheelRouting::AlternateScroll
        } else {
            WheelRouting::HostScroll
        })
    }

    pub fn encode_mouse_button(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        let mouse_report = self
            .input_state()
            .is_some_and(|state| state.mouse_protocol_mode.reporting_enabled())
            || self.handoff_mouse_reporting_fallback_enabled();
        if !mouse_report {
            return None;
        }
        self.terminal
            .encode_mouse_button(kind, column, row, modifiers)
            .or_else(|| self.encode_handoff_mouse_button(kind, column, row, modifiers))
    }

    pub fn encode_mouse_motion(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        self.terminal
            .encode_mouse_motion(kind, column, row, modifiers)
    }

    pub fn encode_mouse_wheel(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        let mouse_report = self.wheel_routing() == Some(WheelRouting::MouseReport)
            || self.handoff_mouse_reporting_fallback_enabled();
        if !mouse_report {
            return None;
        }
        self.terminal
            .encode_mouse_wheel(kind, column, row, modifiers)
            .or_else(|| self.encode_handoff_mouse_wheel(kind, column, row, modifiers))
    }

    #[cfg(unix)]
    fn handoff_mouse_reporting_fallback_enabled(&self) -> bool {
        self.handoff_input_state
            .is_some_and(crate::pane::InputState::mouse_reporting_enabled)
    }

    #[cfg(not(unix))]
    fn handoff_mouse_reporting_fallback_enabled(&self) -> bool {
        false
    }

    #[cfg(unix)]
    fn encode_handoff_mouse_button(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        let input_state = self.handoff_input_state?;
        if !input_state.mouse_reporting_enabled() {
            return None;
        }
        crate::input::encode_mouse_button(
            kind,
            column,
            row,
            modifiers,
            input_state.mouse_protocol_encoding,
        )
    }

    #[cfg(not(unix))]
    fn encode_handoff_mouse_button(
        &self,
        _kind: crossterm::event::MouseEventKind,
        _column: u16,
        _row: u16,
        _modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        None
    }

    #[cfg(unix)]
    fn encode_handoff_mouse_wheel(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        let input_state = self.handoff_input_state?;
        if !input_state.mouse_reporting_enabled() {
            return None;
        }
        crate::input::encode_mouse_scroll(
            kind,
            column,
            row,
            modifiers,
            input_state.mouse_protocol_encoding,
        )
    }

    #[cfg(not(unix))]
    fn encode_handoff_mouse_wheel(
        &self,
        _kind: crossterm::event::MouseEventKind,
        _column: u16,
        _row: u16,
        _modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        None
    }

    pub fn encode_alternate_scroll(
        &self,
        kind: crossterm::event::MouseEventKind,
    ) -> Option<Vec<u8>> {
        self.input_state()?;
        if self.wheel_routing()? != WheelRouting::AlternateScroll {
            return None;
        }
        let key = match kind {
            crossterm::event::MouseEventKind::ScrollUp => crossterm::event::KeyCode::Up,
            crossterm::event::MouseEventKind::ScrollDown => crossterm::event::KeyCode::Down,
            _ => return None,
        };
        Some(self.encode_terminal_key(crate::input::TerminalKey::new(
            key,
            crossterm::event::KeyModifiers::empty(),
        )))
    }

    /// Get the current working directory of the child shell process, or the one
    /// it reported when the process has none to offer.
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        let pid = self.child_pid.load(Ordering::Relaxed);
        usable_process_cwd(pid)
            .or_else(|| reported_cwd::local_directory(&self.terminal.reported_cwd()?))
    }

    /// Get the current working directory of the process group controlling the pane PTY.
    pub fn foreground_cwd(&self) -> Option<std::path::PathBuf> {
        #[cfg(unix)]
        {
            let pid = self.child_pid.load(Ordering::Acquire);
            let shell_cwd = usable_process_cwd(pid);
            let foreground_pgid = crate::platform::foreground_process_group_id(pid)
                .or_else(|| self.io.foreground_process_group_id());
            let leader_cwd = foreground_pgid.and_then(usable_process_cwd);

            if leader_cwd.as_ref() == shell_cwd.as_ref() {
                foreground_member_cwd_different_from_shell(pid, shell_cwd.as_ref()).or(leader_cwd)
            } else {
                leader_cwd
                    .or_else(|| foreground_member_cwd_different_from_shell(pid, shell_cwd.as_ref()))
            }
        }

        #[cfg(not(unix))]
        {
            None
        }
    }

    pub fn foreground_process_name(&self) -> Option<String> {
        self.foreground_process_name.get()
    }

    /// Refreshes the cached foreground program name. Returns true when the name
    /// changed right away; a later change arrives as
    /// [`AppEvent::ForegroundProgramChanged`].
    pub fn refresh_foreground_process_name(&self, events: &mpsc::Sender<AppEvent>) -> bool {
        let pid = self.child_pid.load(Ordering::Acquire);
        pid > 0 && self.foreground_process_name.refresh(pid, events)
    }
}

#[cfg(test)]
impl PaneRuntime {
    pub(crate) fn test_with_channel(cols: u16, rows: u16) -> (Self, mpsc::Receiver<Bytes>) {
        Self::test_with_channel_and_scrollback_bytes(cols, rows, 0, &[], 4)
    }

    pub(crate) fn test_with_channel_capacity(
        cols: u16,
        rows: u16,
        capacity: usize,
    ) -> (Self, mpsc::Receiver<Bytes>) {
        Self::test_with_channel_and_scrollback_bytes(cols, rows, 0, &[], capacity)
    }

    pub(crate) fn test_with_screen_bytes(cols: u16, rows: u16, bytes: &[u8]) -> Self {
        Self::test_with_scrollback_bytes(cols, rows, 0, bytes)
    }

    pub(crate) fn test_process_pty_bytes(&self, bytes: &[u8]) {
        let (tx, _rx) = mpsc::channel(1);
        let _ = self.terminal.process_pty_bytes(self.pane_id, 0, bytes, &tx);
    }

    pub(crate) fn test_with_scrollback_bytes(
        cols: u16,
        rows: u16,
        scrollback_limit_bytes: usize,
        bytes: &[u8],
    ) -> Self {
        Self::test_with_channel_and_scrollback_bytes(cols, rows, scrollback_limit_bytes, bytes, 4).0
    }

    pub(crate) fn test_with_channel_and_scrollback_bytes(
        cols: u16,
        rows: u16,
        scrollback_limit_bytes: usize,
        bytes: &[u8],
        channel_capacity: usize,
    ) -> (Self, mpsc::Receiver<Bytes>) {
        let (tx, rx) = mpsc::channel(channel_capacity);
        let (resize_tx, _resize_rx) = watch::channel((rows, cols, 0, 0));
        let mut terminal =
            crate::ghostty::Terminal::new(cols, rows, scrollback_limit_bytes).unwrap();
        terminal.write(bytes);

        (
            Self {
                pane_id: PaneId::from_raw(0),
                terminal: Arc::new(PaneTerminal::new(
                    GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap(),
                )),
                io: PaneRuntimeIo::TestChannel {
                    sender: tx,
                    resize_tx,
                },
                current_size: Cell::new((rows, cols, 0, 0)),
                child_pid: Arc::new(AtomicU32::new(0)),
                foreground_process_name: Default::default(),
                child_wait_completed: None,
                kitty_keyboard_flags: Arc::new(AtomicU16::new(0)),
                handoff_input_state: None,
                pty_debug_timings: Arc::new(Mutex::new(PtyDebugTimings::default())),
                preserve_processes_on_drop: true,
                detect_handle: tokio::spawn(async {}).abort_handle(),
            },
            rx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn foreground_process(pid: u32, argv: Option<Vec<&str>>) -> crate::platform::ForegroundProcess {
        crate::platform::ForegroundProcess {
            pid,
            name: format!("process-{pid}"),
            argv0: None,
            argv: argv.map(|argv| argv.into_iter().map(str::to_string).collect()),
            cmdline: None,
        }
    }

    #[tokio::test]
    async fn a_program_that_never_ends_its_frame_is_shown_after_a_timeout() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(10, 2, 0).unwrap();
        let terminal = Arc::new(PaneTerminal::new(
            GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap(),
        ));
        let (events, _events_rx) = mpsc::channel(4);
        let render = RenderRequester {
            pane_id: PaneId::from_raw(1),
            signal: Arc::default(),
            notify: Arc::default(),
        };
        let mut read = pty_read_handler(
            render.pane_id,
            terminal.clone(),
            Arc::default(),
            tx,
            events,
            render.clone(),
        );

        terminal.collect_dirty_patch(10, 2);
        read(b"\x1b[?2026hhalf");
        assert!(!render.signal.is_pending());
        tokio::time::timeout(std::time::Duration::from_secs(10), render.notify.notified())
            .await
            .expect("render request after the hold timed out");
        assert!(render.signal.is_pending());
        let TerminalDirtyPatchOutcome::Patch(patch) = terminal.collect_dirty_patch(10, 2) else {
            panic!("the unfinished frame should be collected");
        };
        assert_eq!(patch.rows[0].1[0].symbol, "h");

        render.signal.take();
        read(b"more");
        assert!(render.signal.is_pending());
    }

    #[test]
    fn foreground_argv_selection_ignores_idle_shell() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 42,
            processes: vec![foreground_process(42, Some(vec!["/bin/sh"]))],
        };

        assert_eq!(select_foreground_process_argv(42, &job), None);
    }

    #[test]
    fn foreground_argv_selection_prefers_process_group_leader() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 100,
            processes: vec![
                foreground_process(101, Some(vec!["helper"])),
                foreground_process(100, Some(vec!["vim", "src/main.rs"])),
            ],
        };

        assert_eq!(
            select_foreground_process_argv(42, &job),
            Some(vec!["vim".to_string(), "src/main.rs".to_string()])
        );
    }

    #[test]
    fn foreground_argv_selection_falls_back_to_first_non_shell_member() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 100,
            processes: vec![
                foreground_process(100, None),
                foreground_process(101, Some(vec!["less", "README.md"])),
            ],
        };

        assert_eq!(
            select_foreground_process_argv(42, &job),
            Some(vec!["less".to_string(), "README.md".to_string()])
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_lookup_follows_the_job_that_owns_the_terminal() {
        let (events, mut event_rx) = mpsc::channel(8);
        let runtime = PaneRuntime::spawn(
            PaneId::from_raw(7),
            24,
            80,
            std::env::temp_dir(),
            0,
            crate::terminal_theme::TerminalTheme::default(),
            PaneShellConfig::new("/bin/sh", crate::config::ShellModeConfig::NonLogin),
            events.clone(),
            Arc::new(Notify::new()),
            Arc::default(),
        )
        .unwrap();
        let shell_pid = runtime.child_pid().unwrap();
        assert_eq!(foreground_process_argv(shell_pid), None);

        let sleep = vec!["sleep".to_string(), "30".to_string()];
        runtime
            .send_bytes(Bytes::from_static(b"sleep 30\n"))
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while foreground_process_argv(shell_pid) != Some(sleep.clone()) {
            assert!(
                std::time::Instant::now() < deadline,
                "sleep never became the foreground job"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        while runtime.foreground_process_name().as_deref() != Some("sleep") {
            assert!(
                std::time::Instant::now() < deadline,
                "foreground name was not refreshed"
            );
            runtime.refresh_foreground_process_name(&events);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        event_rx.close();
        runtime.shutdown();
    }

    #[cfg(target_os = "linux")]
    fn spawn_test_shell(events: mpsc::Sender<AppEvent>) -> PaneRuntime {
        PaneRuntime::spawn(
            PaneId::from_raw(8),
            24,
            80,
            std::env::temp_dir(),
            0,
            crate::terminal_theme::TerminalTheme::default(),
            PaneShellConfig::new("/bin/sh", crate::config::ShellModeConfig::NonLogin),
            events,
            Arc::new(Notify::new()),
            Arc::default(),
        )
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    async fn background_job_pid(runtime: &PaneRuntime, command: &str) -> u32 {
        let pid_file = std::env::temp_dir().join(format!(
            "gmux-pane-job-{}-{}",
            std::process::id(),
            runtime.child_pid().unwrap()
        ));
        runtime
            .send_bytes(Bytes::from(format!(
                "{command} >/dev/null 2>&1 & echo $! > '{}'\n",
                pid_file.display()
            )))
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let pid = std::fs::read_to_string(&pid_file)
                .ok()
                .filter(|text| text.ends_with('\n'))
                .and_then(|text| text.trim().parse().ok());
            if let Some(pid) = pid {
                std::fs::remove_file(&pid_file).unwrap();
                return pid;
            }
            assert!(std::time::Instant::now() < deadline, "job did not start");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn detached_job_survives_when_the_shell_exits_by_itself() {
        let (events, mut event_rx) = mpsc::channel(8);
        let runtime = spawn_test_shell(events);
        let job = background_job_pid(&runtime, "nohup sleep 300").await;

        runtime
            .send_bytes(Bytes::from_static(b"exit\n"))
            .await
            .unwrap();
        let died = tokio::time::timeout(std::time::Duration::from_secs(10), event_rx.recv())
            .await
            .unwrap();
        assert!(matches!(
            died,
            Some(AppEvent::PaneDied {
                interrupted: false,
                ..
            })
        ));
        runtime.shutdown();
        wait_for_pane_shutdowns(std::time::Duration::from_secs(5));
        // The hangup of the closed terminal is delivered asynchronously.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let survived = crate::platform::process_exists(job);
        crate::platform::signal_processes(&[job], crate::platform::Signal::Kill);
        assert!(survived);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn closing_a_running_pane_kills_stubborn_jobs_in_the_background() {
        let (events, mut event_rx) = mpsc::channel(8);
        let runtime = spawn_test_shell(events);
        let job = background_job_pid(
            &runtime,
            "sh -c 'trap \"\" HUP TERM; while :; do sleep 0.05; done'",
        )
        .await;

        let started = std::time::Instant::now();
        runtime.shutdown();
        assert!(started.elapsed() < std::time::Duration::from_millis(150));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::platform::process_exists(job) {
            assert!(std::time::Instant::now() < deadline, "job was not killed");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(matches!(
            event_rx.recv().await,
            Some(AppEvent::PaneDied {
                interrupted: true,
                ..
            })
        ));
    }

    fn capture_shell_output(command: &str, pane_term: &str, extra_env: &[(&str, &str)]) -> String {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let output_path = std::env::temp_dir().join(format!(
            "gmux-pane-term-test-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg(format!("{command} > '{}'", output_path.display()));
        cmd.cwd(std::env::current_dir().unwrap());
        cmd.env("TERM", "xterm-ghostty");
        cmd.env("COLORTERM", "falsecolor");
        apply_pane_terminal_env(&mut cmd, pane_term);
        for (key, value) in extra_env {
            cmd.env(key, value);
        }

        let mut child = pair.slave.spawn_command(cmd).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "shell command failed: {status:?}");

        let output = std::fs::read_to_string(&output_path).unwrap();
        let _ = std::fs::remove_file(output_path);
        output
    }

    #[test]
    fn pane_shell_prefers_configured_shell() {
        assert_eq!(
            pane_shell_from("/usr/bin/nu", Some("/bin/bash".to_string())),
            "/usr/bin/nu"
        );
    }

    #[test]
    fn pane_shell_falls_back_to_shell_env() {
        assert_eq!(
            pane_shell_from("", Some("/bin/bash".to_string())),
            "/bin/bash"
        );
    }

    #[test]
    fn pane_shell_ignores_empty_values() {
        assert_eq!(pane_shell_from("   ", Some("  ".to_string())), "/bin/sh");
        assert_eq!(pane_shell_from("", None), "/bin/sh");
    }

    #[test]
    fn shell_mode_auto_uses_login_shell_only_on_macos() {
        assert!(shell_mode_uses_login_shell(
            crate::config::ShellModeConfig::Auto,
            true
        ));
        assert!(!shell_mode_uses_login_shell(
            crate::config::ShellModeConfig::Auto,
            false
        ));
        assert!(shell_mode_uses_login_shell(
            crate::config::ShellModeConfig::Login,
            false
        ));
        assert!(!shell_mode_uses_login_shell(
            crate::config::ShellModeConfig::NonLogin,
            true
        ));
    }

    #[test]
    fn login_shell_builder_uses_default_prog_with_resolved_shell_env() {
        let cmd = pane_shell_command_builder_for_target(
            PaneShellConfig::new("/bin/sh", crate::config::ShellModeConfig::Login),
            false,
        )
        .unwrap();
        assert!(cmd.is_default_prog());
        assert_eq!(
            cmd.get_env("SHELL").and_then(std::ffi::OsStr::to_str),
            Some("/bin/sh")
        );
    }

    #[test]
    fn auto_shell_builder_uses_login_shell_on_macos_target() {
        let cmd = pane_shell_command_builder_for_target(
            PaneShellConfig::new("/bin/sh", crate::config::ShellModeConfig::Auto),
            true,
        )
        .unwrap();
        assert!(cmd.is_default_prog());
        assert_eq!(
            cmd.get_env("SHELL").and_then(std::ffi::OsStr::to_str),
            Some("/bin/sh")
        );
    }

    #[test]
    fn auto_shell_builder_keeps_direct_shell_on_non_macos_target() {
        let cmd = pane_shell_command_builder_for_target(
            PaneShellConfig::new("/bin/sh", crate::config::ShellModeConfig::Auto),
            false,
        )
        .unwrap();
        assert!(!cmd.is_default_prog());
        assert_eq!(cmd.get_argv(), &[std::ffi::OsString::from("/bin/sh")]);
    }

    #[test]
    fn login_shell_builder_rejects_missing_shell_instead_of_falling_back() {
        let err = pane_shell_command_builder_for_target(
            PaneShellConfig::new(
                "/__gmux_missing_shell__",
                crate::config::ShellModeConfig::Login,
            ),
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn login_shell_builder_resolves_bare_shell_names_from_path() {
        let _lock = crate::test_support::env_lock();
        let base = std::env::temp_dir().join(format!(
            "gmux-login-shell-path-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let shell = bin.join("fake-shell");
        std::fs::write(&shell, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let original_path = std::env::var_os("PATH");
        std::env::set_var("PATH", &bin);

        let cmd = pane_shell_command_builder_for_target(
            PaneShellConfig::new("fake-shell", crate::config::ShellModeConfig::Login),
            false,
        )
        .unwrap();

        assert!(cmd.is_default_prog());
        assert_eq!(
            cmd.get_env("SHELL").and_then(std::ffi::OsStr::to_str),
            shell.to_str()
        );
        match original_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn login_shell_resolution_preserves_shell_paths() {
        assert_eq!(resolve_shell_for_login_mode("/bin/sh").unwrap(), "/bin/sh");
    }

    #[test]
    fn non_login_shell_builder_execs_resolved_shell_directly() {
        let cmd = pane_shell_command_builder(PaneShellConfig::new(
            "/bin/sh",
            crate::config::ShellModeConfig::NonLogin,
        ))
        .unwrap();
        assert!(!cmd.is_default_prog());
        assert_eq!(cmd.get_argv(), &[std::ffi::OsString::from("/bin/sh")]);
    }

    #[test]
    fn pane_terminal_identity_overrides_outer_terminal_env() {
        let output = capture_shell_output(
            "printf '%s\\n%s\\n' \"$TERM\" \"$COLORTERM\"",
            PANE_TERM,
            &[],
        );
        assert_eq!(output, "xterm-ghostty\ntruecolor\n");
    }

    #[test]
    fn pane_terminal_identity_uses_configured_term() {
        let output = capture_shell_output(
            "printf '%s\\n%s\\n' \"$TERM\" \"$COLORTERM\"",
            "xterm-256color",
            &[],
        );
        assert_eq!(output, "xterm-256color\ntruecolor\n");
    }

    #[test]
    fn pane_terminal_identity_allows_explicit_override() {
        let output = capture_shell_output(
            "printf '%s\\n%s\\n' \"$TERM\" \"$COLORTERM\"",
            PANE_TERM,
            &[("TERM", "vt100"), ("COLORTERM", "24bit")],
        );
        assert_eq!(output, "vt100\n24bit\n");
    }

    #[tokio::test]
    async fn handoff_runtime_state_captures_terminal_input_state() {
        let runtime = PaneRuntime::test_with_screen_bytes(
            80,
            24,
            b"\x1b[>5u\x1b[>4;2m\x1b[?1h\x1b[?2004h\x1b[?1004h\x1b[?1002h\x1b[?1006h",
        );

        let pane = runtime.handoff_runtime_state(12);

        assert_eq!(pane.keyboard_protocol_flags, 5);
        assert_eq!(
            pane.input_state,
            Some(InputState {
                alternate_screen: false,
                application_cursor: true,
                bracketed_paste: true,
                focus_reporting: true,
                mouse_protocol_mode: crate::input::MouseProtocolMode::ButtonMotion,
                mouse_protocol_encoding: crate::input::MouseProtocolEncoding::Sgr,
                mouse_alternate_scroll: true,
                modify_other_keys: true,
            })
        );
    }

    #[tokio::test]
    async fn unbracketed_paste_sends_carriage_returns() {
        let (runtime, _rx) = PaneRuntime::test_with_channel(20, 5);
        let paste = || runtime.paste_payload("one\r\ntwo\nthree\r");
        assert_eq!(paste(), "one\rtwo\rthree\r");
        runtime.test_process_pty_bytes(b"\x1b[?2004h");
        assert_eq!(paste(), "\x1b[200~one\r\ntwo\nthree\r\x1b[201~");
    }

    #[tokio::test]
    async fn focus_events_are_forwarded_when_enabled() {
        let (tx, mut rx) = mpsc::channel(4);
        let (resize_tx, _resize_rx) = watch::channel((80, 24, 0, 0));
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal
            .mode_set(crate::ghostty::MODE_FOCUS_EVENT, true)
            .unwrap();
        let runtime = PaneRuntime {
            pane_id: PaneId::from_raw(0),
            terminal: Arc::new(PaneTerminal::new(
                GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap(),
            )),
            io: PaneRuntimeIo::TestChannel {
                sender: tx,
                resize_tx,
            },
            current_size: Cell::new((80, 24, 0, 0)),
            child_pid: Arc::new(AtomicU32::new(0)),
            foreground_process_name: Default::default(),
            child_wait_completed: None,
            kitty_keyboard_flags: Arc::new(AtomicU16::new(0)),
            handoff_input_state: None,
            pty_debug_timings: Arc::new(Mutex::new(PtyDebugTimings::default())),
            preserve_processes_on_drop: true,
            detect_handle: tokio::spawn(async {}).abort_handle(),
        };

        assert!(runtime.try_send_focus_event(crate::ghostty::FocusEvent::Gained));
        assert_eq!(rx.recv().await.unwrap(), Bytes::from_static(b"\x1b[I"));
    }

    #[tokio::test]
    async fn focus_events_are_suppressed_when_disabled() {
        let (tx, mut rx) = mpsc::channel(4);
        let (resize_tx, _resize_rx) = watch::channel((80, 24, 0, 0));
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let runtime = PaneRuntime {
            pane_id: PaneId::from_raw(0),
            terminal: Arc::new(PaneTerminal::new(
                GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap(),
            )),
            io: PaneRuntimeIo::TestChannel {
                sender: tx,
                resize_tx,
            },
            current_size: Cell::new((80, 24, 0, 0)),
            child_pid: Arc::new(AtomicU32::new(0)),
            foreground_process_name: Default::default(),
            child_wait_completed: None,
            kitty_keyboard_flags: Arc::new(AtomicU16::new(0)),
            handoff_input_state: None,
            pty_debug_timings: Arc::new(Mutex::new(PtyDebugTimings::default())),
            preserve_processes_on_drop: true,
            detect_handle: tokio::spawn(async {}).abort_handle(),
        };

        assert!(!runtime.try_send_focus_event(crate::ghostty::FocusEvent::Gained));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), rx.recv())
                .await
                .is_err()
        );
    }
}
