use crossterm::event::{KeyCode, KeyModifiers};

pub(super) fn ghostty_key_event_from_terminal_key(
    key: crate::input::TerminalKey,
) -> Option<crate::ghostty::KeyEvent> {
    let mut event = crate::ghostty::KeyEvent::new().ok()?;
    event.set_action(match key.kind {
        crossterm::event::KeyEventKind::Press => {
            crate::ghostty::ffi::GhosttyKeyAction_GHOSTTY_KEY_ACTION_PRESS
        }
        crossterm::event::KeyEventKind::Release => {
            crate::ghostty::ffi::GhosttyKeyAction_GHOSTTY_KEY_ACTION_RELEASE
        }
        crossterm::event::KeyEventKind::Repeat => {
            crate::ghostty::ffi::GhosttyKeyAction_GHOSTTY_KEY_ACTION_REPEAT
        }
    });
    event.set_mods(ghostty_mods_from_key_modifiers(key.modifiers));
    event.set_key(ghostty_key_from_crossterm_key_code(key.code)?);

    if let KeyCode::Char(c) = key.code {
        let shifted = key
            .modifiers
            .contains(KeyModifiers::SHIFT)
            .then(|| shifted_char(key, c))
            .flatten();
        if shifted.is_some() {
            event.set_consumed_mods(crate::ghostty::MOD_SHIFT);
        }
        event.set_utf8(shifted.unwrap_or(c).encode_utf8(&mut [0; 4]));
        let unshifted = if key.modifiers.contains(KeyModifiers::SHIFT) {
            c.to_ascii_lowercase()
        } else {
            c
        };
        event.set_unshifted_codepoint(unshifted as u32);
    } else {
        event.set_utf8("");
    }

    Some(event)
}

fn shifted_char(key: crate::input::TerminalKey, c: char) -> Option<char> {
    key.shifted_codepoint
        .and_then(char::from_u32)
        .or_else(|| c.is_ascii_alphabetic().then(|| c.to_ascii_uppercase()))
}

/// Keys that Ghostty encodes for programs that negotiated no key protocol. All
/// others keep the gmux encoding, because Ghostty adds CSI u forms that such
/// programs do not expect.
pub(super) fn ghostty_encodes_legacy_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Backspace
            | KeyCode::Enter
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::Esc
            | KeyCode::F(1..=12)
    )
}

pub(super) fn ghostty_mods_from_key_modifiers(modifiers: crossterm::event::KeyModifiers) -> u16 {
    let mut ghostty_mods = 0u16;
    if modifiers.contains(crossterm::event::KeyModifiers::SHIFT) {
        ghostty_mods |= crate::ghostty::MOD_SHIFT;
    }
    if modifiers.contains(crossterm::event::KeyModifiers::CONTROL) {
        ghostty_mods |= crate::ghostty::MOD_CTRL;
    }
    if modifiers.contains(crossterm::event::KeyModifiers::ALT) {
        ghostty_mods |= crate::ghostty::MOD_ALT;
    }
    if modifiers.contains(crossterm::event::KeyModifiers::SUPER) {
        ghostty_mods |= crate::ghostty::MOD_SUPER;
    }
    ghostty_mods
}

pub(super) fn ghostty_mouse_encoder_for_terminal(
    terminal: &crate::ghostty::Terminal,
) -> Option<crate::ghostty::MouseEncoder> {
    let mut encoder = crate::ghostty::MouseEncoder::new().ok()?;
    encoder.set_from_terminal(terminal);
    if terminal
        .mode_get(crate::ghostty::MODE_MOUSE_SGR_PIXELS)
        .ok()?
    {
        // Gmux receives host mouse positions in terminal cells. Downgrade
        // SGR-pixels to normal SGR so forwarded coordinates stay cell-local.
        encoder.set_format(crate::ghostty::MOUSE_FORMAT_SGR);
    }
    let cols = terminal.cols().ok()? as u32;
    let rows = terminal.rows().ok()? as u32;
    encoder.set_size(cols, rows, 1, 1);
    Some(encoder)
}

pub(super) fn ghostty_mouse_event_from_button_kind(
    kind: crossterm::event::MouseEventKind,
    column: u16,
    row: u16,
    modifiers: crossterm::event::KeyModifiers,
) -> Option<crate::ghostty::MouseEvent> {
    let mut event = crate::ghostty::MouseEvent::new().ok()?;
    let (action, button) = match kind {
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => (
            crate::ghostty::MOUSE_ACTION_PRESS,
            Some(crate::ghostty::MOUSE_BUTTON_LEFT),
        ),
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Middle) => (
            crate::ghostty::MOUSE_ACTION_PRESS,
            Some(crate::ghostty::MOUSE_BUTTON_MIDDLE),
        ),
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right) => (
            crate::ghostty::MOUSE_ACTION_PRESS,
            Some(crate::ghostty::MOUSE_BUTTON_RIGHT),
        ),
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left) => (
            crate::ghostty::MOUSE_ACTION_RELEASE,
            Some(crate::ghostty::MOUSE_BUTTON_LEFT),
        ),
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Middle) => (
            crate::ghostty::MOUSE_ACTION_RELEASE,
            Some(crate::ghostty::MOUSE_BUTTON_MIDDLE),
        ),
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Right) => (
            crate::ghostty::MOUSE_ACTION_RELEASE,
            Some(crate::ghostty::MOUSE_BUTTON_RIGHT),
        ),
        crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left) => (
            crate::ghostty::MOUSE_ACTION_MOTION,
            Some(crate::ghostty::MOUSE_BUTTON_LEFT),
        ),
        crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Middle) => (
            crate::ghostty::MOUSE_ACTION_MOTION,
            Some(crate::ghostty::MOUSE_BUTTON_MIDDLE),
        ),
        crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Right) => (
            crate::ghostty::MOUSE_ACTION_MOTION,
            Some(crate::ghostty::MOUSE_BUTTON_RIGHT),
        ),
        _ => return None,
    };
    event.set_action(action);
    if let Some(button) = button {
        event.set_button(button);
    } else {
        event.clear_button();
    }
    event.set_mods(ghostty_mods_from_key_modifiers(modifiers));
    event.set_position(column as f32, row as f32);
    Some(event)
}

pub(super) fn ghostty_mouse_event_from_motion_kind(
    kind: crossterm::event::MouseEventKind,
    column: u16,
    row: u16,
    modifiers: crossterm::event::KeyModifiers,
) -> Option<crate::ghostty::MouseEvent> {
    if kind != crossterm::event::MouseEventKind::Moved {
        return None;
    }

    let mut event = crate::ghostty::MouseEvent::new().ok()?;
    event.set_action(crate::ghostty::MOUSE_ACTION_MOTION);
    event.clear_button();
    event.set_mods(ghostty_mods_from_key_modifiers(modifiers));
    event.set_position(column as f32, row as f32);
    Some(event)
}

pub(super) fn ghostty_mouse_event_from_wheel_kind(
    kind: crossterm::event::MouseEventKind,
    column: u16,
    row: u16,
    modifiers: crossterm::event::KeyModifiers,
) -> Option<crate::ghostty::MouseEvent> {
    let mut event = crate::ghostty::MouseEvent::new().ok()?;
    event.set_action(crate::ghostty::MOUSE_ACTION_PRESS);
    let button = match kind {
        crossterm::event::MouseEventKind::ScrollUp => crate::ghostty::MOUSE_BUTTON_WHEEL_UP,
        crossterm::event::MouseEventKind::ScrollDown => crate::ghostty::MOUSE_BUTTON_WHEEL_DOWN,
        crossterm::event::MouseEventKind::ScrollLeft => crate::ghostty::MOUSE_BUTTON_WHEEL_LEFT,
        crossterm::event::MouseEventKind::ScrollRight => crate::ghostty::MOUSE_BUTTON_WHEEL_RIGHT,
        _ => return None,
    };
    event.set_button(button);
    event.set_mods(ghostty_mods_from_key_modifiers(modifiers));
    event.set_position(column as f32, row as f32);
    Some(event)
}

fn ghostty_key_from_crossterm_key_code(code: KeyCode) -> Option<u32> {
    use crate::ghostty::ffi;
    use crossterm::event::{MediaKeyCode, ModifierKeyCode};

    match code {
        KeyCode::Backspace => Some(ffi::GhosttyKey_GHOSTTY_KEY_BACKSPACE),
        KeyCode::Enter => Some(ffi::GhosttyKey_GHOSTTY_KEY_ENTER),
        KeyCode::Left => Some(ffi::GhosttyKey_GHOSTTY_KEY_ARROW_LEFT),
        KeyCode::Right => Some(ffi::GhosttyKey_GHOSTTY_KEY_ARROW_RIGHT),
        KeyCode::Up => Some(ffi::GhosttyKey_GHOSTTY_KEY_ARROW_UP),
        KeyCode::Down => Some(ffi::GhosttyKey_GHOSTTY_KEY_ARROW_DOWN),
        KeyCode::Home => Some(ffi::GhosttyKey_GHOSTTY_KEY_HOME),
        KeyCode::End => Some(ffi::GhosttyKey_GHOSTTY_KEY_END),
        KeyCode::PageUp => Some(ffi::GhosttyKey_GHOSTTY_KEY_PAGE_UP),
        KeyCode::PageDown => Some(ffi::GhosttyKey_GHOSTTY_KEY_PAGE_DOWN),
        KeyCode::Tab | KeyCode::BackTab => Some(ffi::GhosttyKey_GHOSTTY_KEY_TAB),
        KeyCode::Delete => Some(ffi::GhosttyKey_GHOSTTY_KEY_DELETE),
        KeyCode::Insert => Some(ffi::GhosttyKey_GHOSTTY_KEY_INSERT),
        KeyCode::Esc => Some(ffi::GhosttyKey_GHOSTTY_KEY_ESCAPE),
        KeyCode::CapsLock => Some(ffi::GhosttyKey_GHOSTTY_KEY_CAPS_LOCK),
        KeyCode::ScrollLock => Some(ffi::GhosttyKey_GHOSTTY_KEY_SCROLL_LOCK),
        KeyCode::NumLock => Some(ffi::GhosttyKey_GHOSTTY_KEY_NUM_LOCK),
        KeyCode::PrintScreen => Some(ffi::GhosttyKey_GHOSTTY_KEY_PRINT_SCREEN),
        KeyCode::Pause => Some(ffi::GhosttyKey_GHOSTTY_KEY_PAUSE),
        KeyCode::Menu => Some(ffi::GhosttyKey_GHOSTTY_KEY_CONTEXT_MENU),
        KeyCode::KeypadBegin => Some(ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_BEGIN),
        KeyCode::Media(media) => Some(match media {
            MediaKeyCode::PlayPause => ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_PLAY_PAUSE,
            MediaKeyCode::Stop => ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_STOP,
            MediaKeyCode::TrackNext => ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_TRACK_NEXT,
            MediaKeyCode::TrackPrevious => ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_TRACK_PREVIOUS,
            MediaKeyCode::LowerVolume => ffi::GhosttyKey_GHOSTTY_KEY_AUDIO_VOLUME_DOWN,
            MediaKeyCode::RaiseVolume => ffi::GhosttyKey_GHOSTTY_KEY_AUDIO_VOLUME_UP,
            MediaKeyCode::MuteVolume => ffi::GhosttyKey_GHOSTTY_KEY_AUDIO_VOLUME_MUTE,
            _ => return None,
        }),
        KeyCode::Modifier(modifier) => Some(match modifier {
            ModifierKeyCode::LeftShift => ffi::GhosttyKey_GHOSTTY_KEY_SHIFT_LEFT,
            ModifierKeyCode::RightShift => ffi::GhosttyKey_GHOSTTY_KEY_SHIFT_RIGHT,
            ModifierKeyCode::LeftControl => ffi::GhosttyKey_GHOSTTY_KEY_CONTROL_LEFT,
            ModifierKeyCode::RightControl => ffi::GhosttyKey_GHOSTTY_KEY_CONTROL_RIGHT,
            ModifierKeyCode::LeftAlt => ffi::GhosttyKey_GHOSTTY_KEY_ALT_LEFT,
            ModifierKeyCode::RightAlt => ffi::GhosttyKey_GHOSTTY_KEY_ALT_RIGHT,
            ModifierKeyCode::LeftSuper => ffi::GhosttyKey_GHOSTTY_KEY_META_LEFT,
            ModifierKeyCode::RightSuper => ffi::GhosttyKey_GHOSTTY_KEY_META_RIGHT,
            _ => return None,
        }),
        KeyCode::F(n @ 13..=25) => Some(ffi::GhosttyKey_GHOSTTY_KEY_F13 + u32::from(n - 13)),
        KeyCode::F(n) => Some(match n {
            1 => ffi::GhosttyKey_GHOSTTY_KEY_F1,
            2 => ffi::GhosttyKey_GHOSTTY_KEY_F2,
            3 => ffi::GhosttyKey_GHOSTTY_KEY_F3,
            4 => ffi::GhosttyKey_GHOSTTY_KEY_F4,
            5 => ffi::GhosttyKey_GHOSTTY_KEY_F5,
            6 => ffi::GhosttyKey_GHOSTTY_KEY_F6,
            7 => ffi::GhosttyKey_GHOSTTY_KEY_F7,
            8 => ffi::GhosttyKey_GHOSTTY_KEY_F8,
            9 => ffi::GhosttyKey_GHOSTTY_KEY_F9,
            10 => ffi::GhosttyKey_GHOSTTY_KEY_F10,
            11 => ffi::GhosttyKey_GHOSTTY_KEY_F11,
            12 => ffi::GhosttyKey_GHOSTTY_KEY_F12,
            _ => return None,
        }),
        KeyCode::Char(c) => {
            Some(ghostty_key_from_char(c).unwrap_or(ffi::GhosttyKey_GHOSTTY_KEY_UNIDENTIFIED))
        }
        _ => None,
    }
}

fn ghostty_key_from_char(c: char) -> Option<u32> {
    use crate::ghostty::ffi;

    match c.to_ascii_lowercase() {
        'a' => Some(ffi::GhosttyKey_GHOSTTY_KEY_A),
        'b' => Some(ffi::GhosttyKey_GHOSTTY_KEY_B),
        'c' => Some(ffi::GhosttyKey_GHOSTTY_KEY_C),
        'd' => Some(ffi::GhosttyKey_GHOSTTY_KEY_D),
        'e' => Some(ffi::GhosttyKey_GHOSTTY_KEY_E),
        'f' => Some(ffi::GhosttyKey_GHOSTTY_KEY_F),
        'g' => Some(ffi::GhosttyKey_GHOSTTY_KEY_G),
        'h' => Some(ffi::GhosttyKey_GHOSTTY_KEY_H),
        'i' => Some(ffi::GhosttyKey_GHOSTTY_KEY_I),
        'j' => Some(ffi::GhosttyKey_GHOSTTY_KEY_J),
        'k' => Some(ffi::GhosttyKey_GHOSTTY_KEY_K),
        'l' => Some(ffi::GhosttyKey_GHOSTTY_KEY_L),
        'm' => Some(ffi::GhosttyKey_GHOSTTY_KEY_M),
        'n' => Some(ffi::GhosttyKey_GHOSTTY_KEY_N),
        'o' => Some(ffi::GhosttyKey_GHOSTTY_KEY_O),
        'p' => Some(ffi::GhosttyKey_GHOSTTY_KEY_P),
        'q' => Some(ffi::GhosttyKey_GHOSTTY_KEY_Q),
        'r' => Some(ffi::GhosttyKey_GHOSTTY_KEY_R),
        's' => Some(ffi::GhosttyKey_GHOSTTY_KEY_S),
        't' => Some(ffi::GhosttyKey_GHOSTTY_KEY_T),
        'u' => Some(ffi::GhosttyKey_GHOSTTY_KEY_U),
        'v' => Some(ffi::GhosttyKey_GHOSTTY_KEY_V),
        'w' => Some(ffi::GhosttyKey_GHOSTTY_KEY_W),
        'x' => Some(ffi::GhosttyKey_GHOSTTY_KEY_X),
        'y' => Some(ffi::GhosttyKey_GHOSTTY_KEY_Y),
        'z' => Some(ffi::GhosttyKey_GHOSTTY_KEY_Z),
        '0' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_0),
        '1' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_1),
        '2' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_2),
        '3' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_3),
        '4' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_4),
        '5' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_5),
        '6' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_6),
        '7' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_7),
        '8' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_8),
        '9' => Some(ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_9),
        '`' => Some(ffi::GhosttyKey_GHOSTTY_KEY_BACKQUOTE),
        '\\' => Some(ffi::GhosttyKey_GHOSTTY_KEY_BACKSLASH),
        '[' => Some(ffi::GhosttyKey_GHOSTTY_KEY_BRACKET_LEFT),
        ']' => Some(ffi::GhosttyKey_GHOSTTY_KEY_BRACKET_RIGHT),
        ',' => Some(ffi::GhosttyKey_GHOSTTY_KEY_COMMA),
        '=' => Some(ffi::GhosttyKey_GHOSTTY_KEY_EQUAL),
        '-' => Some(ffi::GhosttyKey_GHOSTTY_KEY_MINUS),
        '.' => Some(ffi::GhosttyKey_GHOSTTY_KEY_PERIOD),
        '\'' => Some(ffi::GhosttyKey_GHOSTTY_KEY_QUOTE),
        ';' => Some(ffi::GhosttyKey_GHOSTTY_KEY_SEMICOLON),
        '/' => Some(ffi::GhosttyKey_GHOSTTY_KEY_SLASH),
        ' ' => Some(ffi::GhosttyKey_GHOSTTY_KEY_SPACE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::terminal::GhosttyPaneTerminal;
    use super::*;
    use crate::input::{encode_terminal_key, KeyboardProtocol, TerminalKey};
    use crossterm::event::{KeyEventKind, ModifierKeyCode};

    fn pane(setup: &[u8]) -> GhosttyPaneTerminal {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal.write(setup);
        GhosttyPaneTerminal::new(terminal, tx).unwrap()
    }

    fn encoded(pane: &GhosttyPaneTerminal, key: TerminalKey) -> String {
        let protocol = pane.keyboard_protocol().unwrap();
        pane.encode_terminal_key(key, protocol)
            .escape_ascii()
            .to_string()
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> TerminalKey {
        TerminalKey::new(code, modifiers)
    }

    fn all_modifiers() -> impl Iterator<Item = KeyModifiers> {
        (0..64).map(KeyModifiers::from_bits_truncate)
    }

    // Columns: none, shift, ctrl, ctrl+shift, alt, alt+shift, ctrl+alt,
    // ctrl+alt+shift.
    #[rustfmt::skip]
    const LEGACY_SPECIAL_KEYS: &[(KeyCode, [&str; 8])] = &[
        (KeyCode::Backspace, [r"\x7f", r"\x7f", r"\x08", r"\x08", r"\x1b\x7f", r"\x1b\x7f", r"\x1b\x08", r"\x1b\x08"]),
        (KeyCode::Enter, [r"\r", r"\x1b[27;2;13~", r"\x1b[27;5;13~", r"\x1b[27;6;13~", r"\x1b\r", r"\x1b[27;4;13~", r"\x1b[27;7;13~", r"\x1b[27;8;13~"]),
        (KeyCode::Left, [r"\x1b[D", r"\x1b[1;2D", r"\x1b[1;5D", r"\x1b[1;6D", r"\x1b[1;3D", r"\x1b[1;4D", r"\x1b[1;7D", r"\x1b[1;8D"]),
        (KeyCode::Right, [r"\x1b[C", r"\x1b[1;2C", r"\x1b[1;5C", r"\x1b[1;6C", r"\x1b[1;3C", r"\x1b[1;4C", r"\x1b[1;7C", r"\x1b[1;8C"]),
        (KeyCode::Up, [r"\x1b[A", r"\x1b[1;2A", r"\x1b[1;5A", r"\x1b[1;6A", r"\x1b[1;3A", r"\x1b[1;4A", r"\x1b[1;7A", r"\x1b[1;8A"]),
        (KeyCode::Down, [r"\x1b[B", r"\x1b[1;2B", r"\x1b[1;5B", r"\x1b[1;6B", r"\x1b[1;3B", r"\x1b[1;4B", r"\x1b[1;7B", r"\x1b[1;8B"]),
        (KeyCode::Home, [r"\x1b[H", r"\x1b[1;2H", r"\x1b[1;5H", r"\x1b[1;6H", r"\x1b[1;3H", r"\x1b[1;4H", r"\x1b[1;7H", r"\x1b[1;8H"]),
        (KeyCode::End, [r"\x1b[F", r"\x1b[1;2F", r"\x1b[1;5F", r"\x1b[1;6F", r"\x1b[1;3F", r"\x1b[1;4F", r"\x1b[1;7F", r"\x1b[1;8F"]),
        (KeyCode::PageUp, [r"\x1b[5~", r"\x1b[5;2~", r"\x1b[5;5~", r"\x1b[5;6~", r"\x1b[5;3~", r"\x1b[5;4~", r"\x1b[5;7~", r"\x1b[5;8~"]),
        (KeyCode::PageDown, [r"\x1b[6~", r"\x1b[6;2~", r"\x1b[6;5~", r"\x1b[6;6~", r"\x1b[6;3~", r"\x1b[6;4~", r"\x1b[6;7~", r"\x1b[6;8~"]),
        (KeyCode::Tab, [r"\t", r"\x1b[Z", r"\x1b[27;5;9~", r"\x1b[27;6;9~", r"\x1b\t", r"\x1b[27;4;9~", r"\x1b[27;7;9~", r"\x1b[27;8;9~"]),
        (KeyCode::BackTab, [r"\t", r"\x1b[Z", r"\x1b[27;5;9~", r"\x1b[27;6;9~", r"\x1b\t", r"\x1b[27;4;9~", r"\x1b[27;7;9~", r"\x1b[27;8;9~"]),
        (KeyCode::Delete, [r"\x1b[3~", r"\x1b[3;2~", r"\x1b[3;5~", r"\x1b[3;6~", r"\x1b[3;3~", r"\x1b[3;4~", r"\x1b[3;7~", r"\x1b[3;8~"]),
        (KeyCode::Insert, [r"\x1b[2~", r"\x1b[2;2~", r"\x1b[2;5~", r"\x1b[2;6~", r"\x1b[2;3~", r"\x1b[2;4~", r"\x1b[2;7~", r"\x1b[2;8~"]),
        (KeyCode::Esc, [r"\x1b", r"\x1b[27;2;27~", r"\x1b[27;5;27~", r"\x1b[27;6;27~", r"\x1b\x1b", r"\x1b[27;4;27~", r"\x1b[27;7;27~", r"\x1b[27;8;27~"]),
        (KeyCode::F(1), [r"\x1bOP", r"\x1b[1;2P", r"\x1b[1;5P", r"\x1b[1;6P", r"\x1b[1;3P", r"\x1b[1;4P", r"\x1b[1;7P", r"\x1b[1;8P"]),
        (KeyCode::F(2), [r"\x1bOQ", r"\x1b[1;2Q", r"\x1b[1;5Q", r"\x1b[1;6Q", r"\x1b[1;3Q", r"\x1b[1;4Q", r"\x1b[1;7Q", r"\x1b[1;8Q"]),
        (KeyCode::F(3), [r"\x1bOR", r"\x1b[13;2~", r"\x1b[13;5~", r"\x1b[13;6~", r"\x1b[13;3~", r"\x1b[13;4~", r"\x1b[13;7~", r"\x1b[13;8~"]),
        (KeyCode::F(4), [r"\x1bOS", r"\x1b[1;2S", r"\x1b[1;5S", r"\x1b[1;6S", r"\x1b[1;3S", r"\x1b[1;4S", r"\x1b[1;7S", r"\x1b[1;8S"]),
        (KeyCode::F(5), [r"\x1b[15~", r"\x1b[15;2~", r"\x1b[15;5~", r"\x1b[15;6~", r"\x1b[15;3~", r"\x1b[15;4~", r"\x1b[15;7~", r"\x1b[15;8~"]),
        (KeyCode::F(6), [r"\x1b[17~", r"\x1b[17;2~", r"\x1b[17;5~", r"\x1b[17;6~", r"\x1b[17;3~", r"\x1b[17;4~", r"\x1b[17;7~", r"\x1b[17;8~"]),
        (KeyCode::F(7), [r"\x1b[18~", r"\x1b[18;2~", r"\x1b[18;5~", r"\x1b[18;6~", r"\x1b[18;3~", r"\x1b[18;4~", r"\x1b[18;7~", r"\x1b[18;8~"]),
        (KeyCode::F(8), [r"\x1b[19~", r"\x1b[19;2~", r"\x1b[19;5~", r"\x1b[19;6~", r"\x1b[19;3~", r"\x1b[19;4~", r"\x1b[19;7~", r"\x1b[19;8~"]),
        (KeyCode::F(9), [r"\x1b[20~", r"\x1b[20;2~", r"\x1b[20;5~", r"\x1b[20;6~", r"\x1b[20;3~", r"\x1b[20;4~", r"\x1b[20;7~", r"\x1b[20;8~"]),
        (KeyCode::F(10), [r"\x1b[21~", r"\x1b[21;2~", r"\x1b[21;5~", r"\x1b[21;6~", r"\x1b[21;3~", r"\x1b[21;4~", r"\x1b[21;7~", r"\x1b[21;8~"]),
        (KeyCode::F(11), [r"\x1b[23~", r"\x1b[23;2~", r"\x1b[23;5~", r"\x1b[23;6~", r"\x1b[23;3~", r"\x1b[23;4~", r"\x1b[23;7~", r"\x1b[23;8~"]),
        (KeyCode::F(12), [r"\x1b[24~", r"\x1b[24;2~", r"\x1b[24;5~", r"\x1b[24;6~", r"\x1b[24;3~", r"\x1b[24;4~", r"\x1b[24;7~", r"\x1b[24;8~"]),
    ];

    #[rustfmt::skip]
    const LEGACY_APPLICATION_CURSOR_KEYS: &[(KeyCode, [&str; 8])] = &[
        (KeyCode::Left, [r"\x1bOD", r"\x1b[1;2D", r"\x1b[1;5D", r"\x1b[1;6D", r"\x1b[1;3D", r"\x1b[1;4D", r"\x1b[1;7D", r"\x1b[1;8D"]),
        (KeyCode::Right, [r"\x1bOC", r"\x1b[1;2C", r"\x1b[1;5C", r"\x1b[1;6C", r"\x1b[1;3C", r"\x1b[1;4C", r"\x1b[1;7C", r"\x1b[1;8C"]),
        (KeyCode::Up, [r"\x1bOA", r"\x1b[1;2A", r"\x1b[1;5A", r"\x1b[1;6A", r"\x1b[1;3A", r"\x1b[1;4A", r"\x1b[1;7A", r"\x1b[1;8A"]),
        (KeyCode::Down, [r"\x1bOB", r"\x1b[1;2B", r"\x1b[1;5B", r"\x1b[1;6B", r"\x1b[1;3B", r"\x1b[1;4B", r"\x1b[1;7B", r"\x1b[1;8B"]),
        (KeyCode::Home, [r"\x1bOH", r"\x1b[1;2H", r"\x1b[1;5H", r"\x1b[1;6H", r"\x1b[1;3H", r"\x1b[1;4H", r"\x1b[1;7H", r"\x1b[1;8H"]),
        (KeyCode::End, [r"\x1bOF", r"\x1b[1;2F", r"\x1b[1;5F", r"\x1b[1;6F", r"\x1b[1;3F", r"\x1b[1;4F", r"\x1b[1;7F", r"\x1b[1;8F"]),
    ];

    #[test]
    fn legacy_special_keys_keep_their_encoding() {
        for (setup, table) in [
            (&b""[..], LEGACY_SPECIAL_KEYS),
            (b"\x1b[?66h", LEGACY_SPECIAL_KEYS),
            (b"\x1b[>4;1m", LEGACY_SPECIAL_KEYS),
            (b"\x1b[?1h", LEGACY_APPLICATION_CURSOR_KEYS),
        ] {
            let pane = pane(setup);
            for (code, expected) in table {
                for (bits, expected) in expected.iter().enumerate() {
                    let modifiers = KeyModifiers::from_bits_truncate(bits as u8);
                    assert_eq!(
                        encoded(&pane, key(*code, modifiers)),
                        *expected,
                        "{code:?} {modifiers:?} after {}",
                        setup.escape_ascii()
                    );
                }
            }
        }
    }

    #[test]
    fn legacy_characters_and_rare_keys_keep_their_encoding() {
        let characters = (' '..='~')
            .chain("éÉß好ñ€".chars())
            .map(|c| (KeyCode::Char(c), None));
        let shifted = [('1', '!'), ('a', 'A'), ('ß', '?'), ('7', '/')]
            .map(|(c, shifted)| (KeyCode::Char(c), Some(shifted as u32)));
        let rare = [
            KeyCode::F(13),
            KeyCode::Menu,
            KeyCode::Pause,
            KeyCode::KeypadBegin,
            KeyCode::Modifier(ModifierKeyCode::LeftControl),
        ]
        .map(|code| (code, None));
        for setup in [&b""[..], b"\x1b[?1h", b"\x1b[?66h", b"\x1b[>4;1m"] {
            let pane = pane(setup);
            for (code, shifted_codepoint) in characters.clone().chain(shifted).chain(rare) {
                for modifiers in all_modifiers() {
                    let mut key = key(code, modifiers);
                    key.shifted_codepoint = shifted_codepoint;
                    assert_eq!(
                        pane.encode_terminal_key(key, KeyboardProtocol::Legacy),
                        encode_terminal_key(key, KeyboardProtocol::Legacy),
                        "{key:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn releases_encode_to_nothing_unless_the_program_asked() {
        let codes = [
            KeyCode::Char('a'),
            KeyCode::Enter,
            KeyCode::Up,
            KeyCode::F(5),
            KeyCode::Esc,
        ];
        for setup in [&b""[..], b"\x1b[>1u", b"\x1b[>13u", b"\x1b[>4;2m"] {
            let pane = pane(setup);
            for code in codes {
                for modifiers in all_modifiers() {
                    let key = key(code, modifiers).with_kind(KeyEventKind::Release);
                    assert_eq!(encoded(&pane, key), "", "{key:?}");
                }
            }
        }
    }

    #[test]
    fn kitty_flags_apply_to_characters() {
        let none = KeyModifiers::empty();
        let release = |key: TerminalKey| key.with_kind(KeyEventKind::Release);
        let plain = key(KeyCode::Char('a'), none);
        let shifted = key(KeyCode::Char('A'), KeyModifiers::SHIFT);
        let digit = key(KeyCode::Char('1'), KeyModifiers::SHIFT).with_shifted_codepoint(33);
        let ctrl = key(KeyCode::Char('i'), KeyModifiers::CONTROL);
        for (flags, key, expected) in [
            (1, plain, "a"),
            (1, shifted, "A"),
            (1, digit, "!"),
            (1, ctrl, "\\x1b[105;5u"),
            (1, self::key(KeyCode::Char('é'), none), "\\xc3\\xa9"),
            (3, plain, "a"),
            (3, release(plain), "\\x1b[97;1:3u"),
            (3, release(self::key(KeyCode::Enter, none)), ""),
            (3, release(self::key(KeyCode::Up, none)), "\\x1b[1;1:3A"),
            (8, plain, "\\x1b[97u"),
            (8, self::key(KeyCode::Char('é'), none), "\\x1b[233u"),
            (12, shifted, "\\x1b[97:65;2u"),
            (24, plain, "\\x1b[97;;97u"),
            (24, digit, "\\x1b[49;2;33u"),
            (24, ctrl, "\\x1b[105;5u"),
            (
                10,
                release(self::key(KeyCode::Enter, none)),
                "\\x1b[13;1:3u",
            ),
            (
                8,
                self::key(
                    KeyCode::Modifier(ModifierKeyCode::LeftControl),
                    KeyModifiers::CONTROL,
                ),
                "\\x1b[57442;5u",
            ),
            (
                1,
                self::key(KeyCode::Char('a'), KeyModifiers::HYPER),
                "\\x1b[97;17u",
            ),
        ] {
            let pane = pane(format!("\x1b[>{flags}u").as_bytes());
            assert_eq!(encoded(&pane, key), expected, "flags {flags} {key:?}");
        }
    }

    #[test]
    fn modify_other_keys_separates_ctrl_i_from_tab() {
        let pane = pane(b"\x1b[>4;2m");
        let none = KeyModifiers::empty();
        for (code, modifiers, expected) in [
            (KeyCode::Char('i'), KeyModifiers::CONTROL, "\\x1b[27;5;105~"),
            (KeyCode::Tab, none, "\\t"),
            (KeyCode::Char('a'), none, "a"),
            (KeyCode::Char('好'), none, "\\xe5\\xa5\\xbd"),
            (KeyCode::Char('a'), KeyModifiers::ALT, "\\x1b[27;3;97~"),
        ] {
            assert_eq!(encoded(&pane, key(code, modifiers)), expected, "{code:?}");
        }
    }
}
