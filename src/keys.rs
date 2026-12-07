//! Translate crossterm key/mouse events into the byte sequences a remote
//! terminal application expects (xterm conventions).

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

/// xterm modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
fn modifier_param(m: KeyModifiers) -> u8 {
    let mut v = 1;
    if m.contains(KeyModifiers::SHIFT) {
        v += 1;
    }
    if m.contains(KeyModifiers::ALT) {
        v += 2;
    }
    if m.contains(KeyModifiers::CONTROL) {
        v += 4;
    }
    v
}

pub fn encode_key(key: KeyEvent, app_cursor: bool) -> Vec<u8> {
    let mods = key.modifiers;
    let alt = mods.contains(KeyModifiers::ALT);
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let mp = modifier_param(mods);
    let mut out: Vec<u8> = Vec::new();

    // CSI-letter keys (arrows, home, end): ESC [ A / ESC O A / ESC [ 1 ; m A
    let letter = |c: char| -> Vec<u8> {
        if mp > 1 {
            format!("\x1b[1;{mp}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    // CSI-tilde keys: ESC [ n ~ / ESC [ n ; m ~
    let tilde = |n: u8| -> Vec<u8> {
        if mp > 1 {
            format!("\x1b[{n};{mp}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };

    match key.code {
        KeyCode::Char(c) => {
            if alt {
                out.push(0x1b);
            }
            if ctrl {
                let lower = c.to_ascii_lowercase();
                let byte = match lower {
                    'a'..='z' => Some(lower as u8 - b'a' + 1),
                    ' ' | '@' | '2' => Some(0),
                    '[' | '3' => Some(0x1b),
                    '\\' | '4' => Some(0x1c),
                    ']' | '5' => Some(0x1d),
                    '^' | '6' => Some(0x1e),
                    '_' | '7' | '/' => Some(0x1f),
                    '8' | '?' => Some(0x7f),
                    _ => None,
                };
                match byte {
                    Some(b) => out.push(b),
                    None => out.extend(c.to_string().as_bytes()),
                }
            } else {
                out.extend(c.to_string().as_bytes());
            }
        }
        KeyCode::Enter => {
            if alt {
                out.push(0x1b);
            }
            out.push(b'\r');
        }
        KeyCode::Backspace => {
            if alt {
                out.push(0x1b);
            }
            out.push(if ctrl { 0x08 } else { 0x7f });
        }
        KeyCode::Tab => {
            if mods.contains(KeyModifiers::SHIFT) {
                out.extend(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        KeyCode::BackTab => out.extend(b"\x1b[Z"),
        KeyCode::Esc => {
            if alt {
                out.push(0x1b);
            }
            out.push(0x1b);
        }
        KeyCode::Up => out = letter('A'),
        KeyCode::Down => out = letter('B'),
        KeyCode::Right => out = letter('C'),
        KeyCode::Left => out = letter('D'),
        KeyCode::Home => out = letter('H'),
        KeyCode::End => out = letter('F'),
        KeyCode::Insert => out = tilde(2),
        KeyCode::Delete => out = tilde(3),
        KeyCode::PageUp => out = tilde(5),
        KeyCode::PageDown => out = tilde(6),
        KeyCode::F(n) => {
            out = match n {
                1..=4 => {
                    let c = (b'P' + (n - 1)) as char;
                    if mp > 1 {
                        format!("\x1b[1;{mp}{c}").into_bytes()
                    } else {
                        format!("\x1bO{c}").into_bytes()
                    }
                }
                5 => tilde(15),
                6 => tilde(17),
                7 => tilde(18),
                8 => tilde(19),
                9 => tilde(20),
                10 => tilde(21),
                11 => tilde(23),
                12 => tilde(24),
                _ => Vec::new(),
            };
        }
        _ => {}
    }
    out
}

/// Undo the Ctrl+Alt that Windows attaches to characters typed (or pasted,
/// which the console delivers as synthesized key presses) through AltGr.
/// Without this an AltGr character such as `@`, `{` or - on a Turkish layout -
/// `i` would be sent to the remote side as ESC + a control byte.
pub fn normalize(key: KeyEvent) -> KeyEvent {
    normalize_with(key, altgr_char)
}

pub fn normalize_with(mut key: KeyEvent, is_altgr: impl Fn(char) -> bool) -> KeyEvent {
    let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
    if let KeyCode::Char(c) = key.code {
        if key.modifiers.contains(both) && is_altgr(c) {
            key.modifiers.remove(both);
        }
    }
    key
}

#[cfg(not(windows))]
fn altgr_char(_: char) -> bool {
    // Unix terminals deliver AltGr characters as plain text already.
    false
}

/// Does any installed keyboard layout produce `c` with AltGr (Ctrl+Alt)?
/// All layouts are consulted because the terminal that synthesizes the key
/// presses may use a different one than this process.
#[cfg(windows)]
fn altgr_char(c: char) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyboardLayoutList(count: i32, list: *mut isize) -> i32;
        fn VkKeyScanExW(ch: u16, layout: isize) -> i16;
    }
    let mut units = [0u16; 2];
    let [unit] = c.encode_utf16(&mut units) else {
        return true; // outside the BMP: never a control combination
    };
    if !c.is_ascii() {
        return true;
    }
    let mut layouts = [0isize; 32];
    // SAFETY: the buffer is valid for `layouts.len()` handles.
    let count = unsafe { GetKeyboardLayoutList(layouts.len() as i32, layouts.as_mut_ptr()) };
    layouts.iter().take(count.max(0) as usize).any(|&layout| {
        // SAFETY: plain value arguments; `layout` came from the call above.
        let scan = unsafe { VkKeyScanExW(*unit, layout) };
        // High byte: 1 = Shift, 2 = Ctrl, 4 = Alt.
        scan != -1 && (scan >> 8) & 0x06 == 0x06
    })
}

/// Parse a function-key name such as "f12".
pub fn parse_fkey(name: &str) -> Option<u8> {
    let n = name.trim().to_ascii_lowercase().strip_prefix('f')?.parse::<u8>().ok()?;
    (1..=12).contains(&n).then_some(n)
}

/// Encode a mouse event at 0-based cell (`col`, `row`) of the pane, or return
/// `None` when the application's mouse mode does not want this event.
pub fn encode_mouse(
    kind: MouseEventKind,
    mods: KeyModifiers,
    col: u16,
    row: u16,
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    let button_code = |b: MouseButton| match b {
        MouseButton::Left => 0u8,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (mut code, release) = match kind {
        MouseEventKind::Down(b) => (button_code(b), false),
        MouseEventKind::Up(b) => {
            if mode == MouseProtocolMode::Press {
                return None;
            }
            (button_code(b), true)
        }
        MouseEventKind::Drag(b) => {
            if !matches!(mode, MouseProtocolMode::ButtonMotion | MouseProtocolMode::AnyMotion) {
                return None;
            }
            (button_code(b) + 32, false)
        }
        MouseEventKind::Moved => {
            if mode != MouseProtocolMode::AnyMotion {
                return None;
            }
            (3 + 32, false)
        }
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
    };
    if mode == MouseProtocolMode::None {
        return None;
    }
    if mods.contains(KeyModifiers::SHIFT) {
        code += 4;
    }
    if mods.contains(KeyModifiers::ALT) {
        code += 8;
    }
    if mods.contains(KeyModifiers::CONTROL) {
        code += 16;
    }
    let (x, y) = (col as u32 + 1, row as u32 + 1);
    Some(match encoding {
        MouseProtocolEncoding::Sgr => {
            format!("\x1b[<{code};{x};{y}{}", if release { 'm' } else { 'M' }).into_bytes()
        }
        MouseProtocolEncoding::Default | MouseProtocolEncoding::Utf8 => {
            let cb = if release { 3 + (code & !0b11) } else { code };
            let utf8 = encoding == MouseProtocolEncoding::Utf8;
            let mut out = b"\x1b[M".to_vec();
            for v in [cb as u32 + 32, x + 32, y + 32] {
                if utf8 {
                    if let Some(c) = char::from_u32(v) {
                        out.extend(c.to_string().as_bytes());
                    }
                } else {
                    out.push(v.min(255) as u8);
                }
            }
            out
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn keys() {
        assert_eq!(encode_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), false), vec![3]);
        assert_eq!(encode_key(key(KeyCode::Char('x'), KeyModifiers::ALT), false), b"\x1bx");
        assert_eq!(encode_key(key(KeyCode::Up, KeyModifiers::NONE), false), b"\x1b[A");
        assert_eq!(encode_key(key(KeyCode::Up, KeyModifiers::NONE), true), b"\x1bOA");
        assert_eq!(encode_key(key(KeyCode::Right, KeyModifiers::CONTROL), true), b"\x1b[1;5C");
        assert_eq!(encode_key(key(KeyCode::Delete, KeyModifiers::NONE), false), b"\x1b[3~");
        assert_eq!(encode_key(key(KeyCode::F(5), KeyModifiers::NONE), false), b"\x1b[15~");
        assert_eq!(encode_key(key(KeyCode::Char('é'), KeyModifiers::NONE), false), "é".as_bytes());
    }

    #[test]
    fn altgr_characters_lose_ctrl_alt() {
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let turkish = |c: char| "i@{|".contains(c);
        // A pasted / AltGr-typed 'i' arrives as Ctrl+Alt+i and must stay an 'i'.
        let fixed = normalize_with(key(KeyCode::Char('i'), altgr), turkish);
        assert_eq!(fixed.modifiers, KeyModifiers::NONE);
        assert_eq!(encode_key(fixed, false), b"i");
        let shifted = normalize_with(key(KeyCode::Char('{'), altgr | KeyModifiers::SHIFT), turkish);
        assert_eq!(shifted.modifiers, KeyModifiers::SHIFT);
        // A real Ctrl+Alt+letter that no layout types with AltGr is untouched.
        let real = normalize_with(key(KeyCode::Char('a'), altgr), turkish);
        assert_eq!(encode_key(real, false), b"");
        // Ctrl alone or Alt alone are never AltGr.
        let ctrl = normalize_with(key(KeyCode::Char('i'), KeyModifiers::CONTROL), turkish);
        assert_eq!(encode_key(ctrl, false), b"	");
        assert_eq!(parse_fkey("F12"), Some(12));
        assert_eq!(parse_fkey("f13"), None);
        assert_eq!(parse_fkey("x"), None);
    }

    #[test]
    fn mouse() {
        let down = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(
            encode_mouse(
                down,
                KeyModifiers::NONE,
                4,
                2,
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Sgr
            )
            .unwrap(),
            b"\x1b[<0;5;3M"
        );
        assert!(
            encode_mouse(
                down,
                KeyModifiers::NONE,
                0,
                0,
                MouseProtocolMode::None,
                MouseProtocolEncoding::Sgr
            )
            .is_none()
        );
    }
}
