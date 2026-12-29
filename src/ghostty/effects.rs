//! Callbacks the terminal invokes while it parses program output.

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::slice;

use super::{ffi, Error, GhosttyResultExt, RenderState, Terminal};

/// Something a program asked for that isn't part of the screen contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEffect {
    Bell,
    /// OSC 9 or OSC 777. The title is empty for OSC 9.
    DesktopNotification {
        title: String,
        body: String,
    },
    /// OSC 9;4.
    Progress(ProgressReport),
    /// Synchronized output (mode 2026) began (`true`) or ended (`false`).
    /// Resizing the terminal and a full reset also end a hold.
    RenderHold(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressReport {
    pub state: ProgressState,
    pub percent: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

impl ProgressState {
    fn from_raw(value: ffi::GhosttyTerminalProgressState) -> Option<Self> {
        match value {
            ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_REMOVE => {
                Some(Self::Remove)
            }
            ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_SET => {
                Some(Self::Set)
            }
            ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR => {
                Some(Self::Error)
            }
            ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_INDETERMINATE => {
                Some(Self::Indeterminate)
            }
            ffi::GhosttyTerminalProgressState_GHOSTTY_TERMINAL_PROGRESS_STATE_PAUSE => {
                Some(Self::Pause)
            }
            _ => None,
        }
    }
}

type WritePtyCallback = dyn FnMut(&[u8]) + Send;
type EffectCallback = dyn FnMut(TerminalEffect) + Send;
type ClipboardWriteCallback = dyn FnMut(&[u8]) -> bool + Send;

/// The library passes one userdata pointer to every callback, so all of them
/// share this allocation.
#[derive(Default)]
pub(super) struct CallbackState {
    write_pty: Option<Box<WritePtyCallback>>,
    effect: Option<Box<EffectCallback>>,
    clipboard_write: Option<Box<ClipboardWriteCallback>>,
    dark: Option<bool>,
    /// Set during a write that captures the frame a render hold keeps on screen.
    held_frame: Option<ffi::GhosttyRenderState>,
    captured_frame: bool,
}

impl CallbackState {
    fn emit(&mut self, effect: TerminalEffect) {
        if let Some(callback) = self.effect.as_mut() {
            contain_panic(|| callback(effect));
        }
    }
}

/// Unwinding out of an `extern "C"` function aborts the process, so every
/// registered callback runs through this.
fn contain_panic<T>(callback: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(callback)).ok()
}

/// # Safety
/// `userdata` must be null or the pointer `Terminal` registered, and no other
/// reference to it may be live. The library never nests callbacks.
unsafe fn callback_state<'a>(userdata: *mut c_void) -> Option<&'a mut CallbackState> {
    unsafe { userdata.cast::<CallbackState>().as_mut() }
}

pub(super) fn borrowed_bytes(value: &ffi::GhosttyString) -> &[u8] {
    if value.ptr.is_null() || value.len == 0 {
        return &[];
    }
    // SAFETY: the library guarantees `len` readable bytes at a non-null `ptr`.
    unsafe { slice::from_raw_parts(value.ptr, value.len) }
}

fn lossy_string(value: &ffi::GhosttyString) -> String {
    String::from_utf8_lossy(borrowed_bytes(value)).into_owned()
}

unsafe extern "C" fn write_pty_trampoline(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    let Some(state) = (unsafe { callback_state(userdata) }) else {
        return;
    };
    if let Some(callback) = state.write_pty.as_mut() {
        contain_panic(|| callback(borrowed_bytes(&ffi::GhosttyString { ptr: data, len })));
    }
}

unsafe extern "C" fn bell_trampoline(_terminal: ffi::GhosttyTerminal, userdata: *mut c_void) {
    if let Some(state) = unsafe { callback_state(userdata) } {
        state.emit(TerminalEffect::Bell);
    }
}

unsafe extern "C" fn notification_trampoline(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    notification: *const ffi::GhosttyTerminalDesktopNotification,
) {
    let (Some(state), Some(notification)) =
        (unsafe { (callback_state(userdata), notification.as_ref()) })
    else {
        return;
    };
    state.emit(TerminalEffect::DesktopNotification {
        title: lossy_string(&notification.title),
        body: lossy_string(&notification.body),
    });
}

unsafe extern "C" fn progress_trampoline(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const ffi::GhosttyTerminalProgressReport,
) {
    let (Some(state), Some(report)) = (unsafe { (callback_state(userdata), report.as_ref()) })
    else {
        return;
    };
    if let Some(progress_state) = ProgressState::from_raw(report.state) {
        state.emit(TerminalEffect::Progress(ProgressReport {
            state: progress_state,
            percent: u8::try_from(report.progress).ok(),
        }));
    }
}

unsafe extern "C" fn color_scheme_trampoline(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    scheme: *mut ffi::GhosttyColorScheme,
) -> bool {
    let (Some(state), Some(scheme)) = (unsafe { (callback_state(userdata), scheme.as_mut()) })
    else {
        return false;
    };
    let Some(dark) = state.dark else {
        return false;
    };
    *scheme = if dark {
        ffi::GhosttyColorScheme_GHOSTTY_COLOR_SCHEME_DARK
    } else {
        ffi::GhosttyColorScheme_GHOSTTY_COLOR_SCHEME_LIGHT
    };
    true
}

unsafe extern "C" fn render_hold_trampoline(
    terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    held: bool,
) {
    if let Some(state) = unsafe { callback_state(userdata) } {
        if let (true, Some(frame)) = (held, state.held_frame) {
            // SAFETY: `write_capturing_hold` borrows the frame for the whole write,
            // and the library allows this call from this callback.
            let result = unsafe { ffi::ghostty_render_state_update(frame, terminal) };
            state.captured_frame = result.into_result().is_ok();
        }
        state.emit(TerminalEffect::RenderHold(held));
    }
}

unsafe extern "C" fn clipboard_write_trampoline(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    write: *const ffi::GhosttyClipboardWrite,
) {
    let (Some(state), Some(request)) = (unsafe { (callback_state(userdata), write.as_ref()) })
    else {
        return;
    };
    let result = match (state.clipboard_write.as_mut(), clipboard_text(request)) {
        (Some(callback), Some(text)) => {
            if contain_panic(|| callback(text)).unwrap_or(false) {
                ffi::GhosttyClipboardWriteResult_GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS
            } else {
                ffi::GhosttyClipboardWriteResult_GHOSTTY_CLIPBOARD_WRITE_RESULT_DENIED
            }
        }
        _ => ffi::GhosttyClipboardWriteResult_GHOSTTY_CLIPBOARD_WRITE_RESULT_UNSUPPORTED,
    };
    if let Some(reply) = request.reply {
        let answer = ffi::GhosttyClipboardWriteReply {
            size: std::mem::size_of::<ffi::GhosttyClipboardWriteReply>(),
            result,
            remember: false,
        };
        // SAFETY: both pointers are live for the call, as the reply contract requires.
        unsafe { reply(write, &answer) };
    }
}

/// The plain text a write puts on the clipboard, empty to clear it.
///
/// Programs such as tmux and vim write to the primary selection as well as, or
/// instead of, the clipboard. gmux has only the clipboard to offer.
fn clipboard_text(write: &ffi::GhosttyClipboardWrite) -> Option<&[u8]> {
    if !matches!(
        write.location,
        ffi::GhosttyClipboardLocation_GHOSTTY_CLIPBOARD_LOCATION_STANDARD
            | ffi::GhosttyClipboardLocation_GHOSTTY_CLIPBOARD_LOCATION_PRIMARY
    ) {
        return None;
    }
    if write.contents.is_null() || write.contents_len == 0 {
        return Some(&[]);
    }
    // SAFETY: the library guarantees contents_len entries that live as long as `write`.
    let contents = unsafe { slice::from_raw_parts(write.contents, write.contents_len) };
    contents
        .iter()
        .find(|content| borrowed_bytes(&content.mime).starts_with(b"text/plain"))
        .map(|content| borrowed_bytes(&content.data))
}

impl Terminal {
    pub fn set_write_pty_callback<F>(&mut self, callback: F) -> Result<(), Error>
    where
        F: FnMut(&[u8]) + Send + 'static,
    {
        // SAFETY: callbacks only run inside library calls, which need `&mut self`.
        unsafe { (*self.callbacks).write_pty = Some(Box::new(callback)) };
        let trampoline: ffi::GhosttyTerminalWritePtyFn = Some(write_pty_trampoline);
        self.set_callback(
            ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_WRITE_PTY,
            trampoline.map_or(std::ptr::null(), |f| f as *const c_void),
        )
    }

    /// Report bells, notifications, progress and render holds to `callback`.
    ///
    /// It runs while the terminal is being written or resized, so it can only
    /// record the effect for the caller to handle afterwards.
    pub fn set_effect_callback<F>(&mut self, callback: F) -> Result<(), Error>
    where
        F: FnMut(TerminalEffect) + Send + 'static,
    {
        // SAFETY: as in `set_write_pty_callback`.
        unsafe { (*self.callbacks).effect = Some(Box::new(callback)) };
        let bell: ffi::GhosttyTerminalBellFn = Some(bell_trampoline);
        let notification: ffi::GhosttyTerminalDesktopNotificationFn = Some(notification_trampoline);
        let progress: ffi::GhosttyTerminalProgressReportFn = Some(progress_trampoline);
        let render_hold: ffi::GhosttyTerminalRenderHoldFn = Some(render_hold_trampoline);
        for (option, function) in [
            (
                ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_BELL,
                bell.map_or(std::ptr::null(), |f| f as *const c_void),
            ),
            (
                ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                notification.map_or(std::ptr::null(), |f| f as *const c_void),
            ),
            (
                ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
                progress.map_or(std::ptr::null(), |f| f as *const c_void),
            ),
            (
                ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
                render_hold.map_or(std::ptr::null(), |f| f as *const c_void),
            ),
        ] {
            self.set_callback(option, function)?;
        }
        Ok(())
    }

    /// Writes program output. If it begins a render hold, `frame` receives the
    /// screen from just before the last one, and this returns true.
    pub fn write_capturing_hold(&mut self, bytes: &[u8], frame: &mut RenderState) -> bool {
        let trampoline: ffi::GhosttyTerminalRenderHoldFn = Some(render_hold_trampoline);
        let registered = self.set_callback(
            ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
            trampoline.map_or(std::ptr::null(), |f| f as *const c_void),
        );
        // SAFETY: as in `set_write_pty_callback`; callbacks cannot run in between.
        unsafe {
            (*self.callbacks).captured_frame = false;
            (*self.callbacks).held_frame = registered.is_ok().then(|| frame.raw());
        }
        self.write(bytes);
        // SAFETY: as above.
        unsafe {
            (*self.callbacks).held_frame = None;
            (*self.callbacks).captured_frame
        }
    }

    /// Answer programs that ask (`CSI ? 996 n`) whether colors are light or dark.
    pub fn set_dark(&mut self, dark: Option<bool>) -> Result<(), Error> {
        // SAFETY: as in `set_write_pty_callback`.
        unsafe { (*self.callbacks).dark = dark };
        let trampoline: ffi::GhosttyTerminalColorSchemeFn = Some(color_scheme_trampoline);
        self.set_callback(
            ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
            trampoline.map_or(std::ptr::null(), |f| f as *const c_void),
        )
    }

    /// Pass text a program copies (OSC 52, OSC 5522 or OSC 1337 Copy) to
    /// `callback`, which returns whether it accepted the write.
    pub fn set_clipboard_write_callback<F>(&mut self, callback: F) -> Result<(), Error>
    where
        F: FnMut(&[u8]) -> bool + Send + 'static,
    {
        // SAFETY: as in `set_write_pty_callback`.
        unsafe { (*self.callbacks).clipboard_write = Some(Box::new(callback)) };
        let trampoline: ffi::GhosttyTerminalClipboardWriteFn = Some(clipboard_write_trampoline);
        self.set_callback(
            ffi::GhosttyTerminalOption_GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
            trampoline.map_or(std::ptr::null(), |f| f as *const c_void),
        )
    }

    fn set_callback(
        &mut self,
        option: ffi::GhosttyTerminalOption,
        function: *const c_void,
    ) -> Result<(), Error> {
        // SAFETY: each caller pairs the option with its documented function type.
        unsafe { ffi::ghostty_terminal_set(self.raw, option, function).into_result() }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn recording_terminal() -> (Terminal, Arc<Mutex<Vec<TerminalEffect>>>) {
        let mut terminal = Terminal::new(20, 5, 0).unwrap();
        let effects = Arc::new(Mutex::new(Vec::new()));
        let recorded = effects.clone();
        terminal
            .set_effect_callback(move |effect| recorded.lock().unwrap().push(effect))
            .unwrap();
        (terminal, effects)
    }

    fn take(effects: &Mutex<Vec<TerminalEffect>>) -> Vec<TerminalEffect> {
        std::mem::take(&mut *effects.lock().unwrap())
    }

    #[test]
    fn reports_bell_but_not_osc_terminators() {
        let (mut terminal, effects) = recording_terminal();
        terminal.write(b"\x1b]2;title\x07");
        assert_eq!(take(&effects), vec![]);
        terminal.write(b"\x07");
        assert_eq!(take(&effects), vec![TerminalEffect::Bell]);
    }

    #[test]
    fn reports_notifications_split_across_writes() {
        let (mut terminal, effects) = recording_terminal();
        terminal.write(b"\x1b]777;notify;Build;fini");
        assert_eq!(take(&effects), vec![]);
        terminal.write(b"shed\x1b\\\x1b]9;plain\x07");
        assert_eq!(
            take(&effects),
            vec![
                TerminalEffect::DesktopNotification {
                    title: "Build".into(),
                    body: "finished".into(),
                },
                TerminalEffect::DesktopNotification {
                    title: String::new(),
                    body: "plain".into(),
                },
            ]
        );
    }

    #[test]
    fn reports_progress_states() {
        let (mut terminal, effects) = recording_terminal();
        terminal.write(b"\x1b]9;4;1;42\x07\x1b]9;4;3\x07\x1b]9;4;0\x07");
        let reported = take(&effects);
        assert_eq!(
            reported[0],
            TerminalEffect::Progress(ProgressReport {
                state: ProgressState::Set,
                percent: Some(42),
            })
        );
        assert_eq!(
            reported[1],
            TerminalEffect::Progress(ProgressReport {
                state: ProgressState::Indeterminate,
                percent: None,
            })
        );
        assert!(matches!(
            reported[2],
            TerminalEffect::Progress(ProgressReport {
                state: ProgressState::Remove,
                ..
            })
        ));
    }

    #[test]
    fn render_hold_is_paired_and_ends_on_resize_and_reset() {
        let (mut terminal, effects) = recording_terminal();
        let pair = vec![
            TerminalEffect::RenderHold(true),
            TerminalEffect::RenderHold(false),
        ];
        terminal.write(b"\x1b[?2026h\x1b[?2026hx\x1b[?2026l\x1b[?2026l");
        assert_eq!(take(&effects), pair);
        terminal.write(b"\x1b[?2026h");
        terminal.resize(21, 5, 8, 16).unwrap();
        assert_eq!(take(&effects), pair);
        terminal.write(b"\x1b[?2026h\x1bc");
        // A full reset also clears any progress report.
        assert_eq!(take(&effects)[..2], pair);
    }

    fn clipboard_writes(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut terminal = Terminal::new(20, 5, 0).unwrap();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let recorded = writes.clone();
        terminal
            .set_clipboard_write_callback(move |text| {
                recorded.lock().unwrap().push(text.to_vec());
                true
            })
            .unwrap();
        for chunk in chunks {
            terminal.write(chunk);
        }
        drop(terminal);
        Arc::try_unwrap(writes).unwrap().into_inner().unwrap()
    }

    #[test]
    fn clipboard_write_accepts_osc52_forms() {
        assert_eq!(
            clipboard_writes(&[b"\x1b]52;c;aGVsbG8=\x07\x1b]52;;d29ybGQ=\x1b\\\x1b]52;c;\x07"]),
            vec![b"hello".to_vec(), b"world".to_vec(), Vec::new()]
        );
    }

    #[test]
    fn clipboard_write_accepts_the_primary_selection() {
        assert_eq!(
            clipboard_writes(&[b"\x1b]52;p;aGVsbG8=\x07"]),
            vec![b"hello".to_vec()]
        );
    }

    #[test]
    fn clipboard_write_handles_every_split_point() {
        let sequence = b"\x1b]52;c;aGVsbG8=\x1b\\";
        for split in 1..sequence.len() {
            let (first, second) = sequence.split_at(split);
            assert_eq!(clipboard_writes(&[first, second]), vec![b"hello".to_vec()]);
        }
    }

    #[test]
    fn clipboard_write_ignores_queries_other_selections_and_bad_base64() {
        assert_eq!(
            clipboard_writes(&[
                b"\x1b]52;c;?\x07\x1b]52;;?\x07",
                b"\x1b]52;p;?\x07\x1b]52;s;aGVsbG8=\x07",
                b"\x1b]52;c;***not-base64***\x07",
                b"\x1b]0;title\x07",
            ]),
            Vec::<Vec<u8>>::new()
        );
    }

    #[test]
    fn kitty_clipboard_write_reports_the_callback_answer() {
        for (accept, status) in [(true, "status=DONE"), (false, "status=EPERM")] {
            let mut terminal = Terminal::new(20, 5, 0).unwrap();
            let replies = Arc::new(Mutex::new(Vec::new()));
            let recorded = replies.clone();
            terminal
                .set_write_pty_callback(move |bytes| recorded.lock().unwrap().extend(bytes))
                .unwrap();
            terminal
                .set_clipboard_write_callback(move |text| {
                    assert_eq!(text, b"hello");
                    accept
                })
                .unwrap();
            terminal.write(
                b"\x1b]5522;type=write\x1b\\\
                \x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;aGVsbG8=\x1b\\\
                \x1b]5522;type=wdata\x1b\\",
            );
            let replies = String::from_utf8(replies.lock().unwrap().clone()).unwrap();
            assert!(replies.contains(status), "{replies:?}");
        }
    }

    #[test]
    fn panicking_callbacks_do_not_unwind_into_ghostty() {
        let mut terminal = Terminal::new(20, 5, 0).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let effect_calls = calls.clone();
        terminal
            .set_effect_callback(move |effect| {
                effect_calls.lock().unwrap().push(format!("{effect:?}"));
                panic!("effect callback failure");
            })
            .unwrap();
        let clipboard_calls = calls.clone();
        terminal
            .set_clipboard_write_callback(move |text| {
                clipboard_calls
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(text).into_owned());
                panic!("clipboard callback failure");
            })
            .unwrap();

        terminal.write(b"\x07\x1b]9;note\x07\x1b]9;4;1;50\x07\x1b[?2026h\x1b]52;c;aGk=\x07after");

        let calls = calls.lock().map(|calls| calls.len());
        assert_eq!(calls.unwrap(), 5);
        assert!(terminal
            .read_text_screen((0, 0), (19, 0), false)
            .unwrap()
            .contains("after"));
    }
}
