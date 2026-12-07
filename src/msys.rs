//! Running inside an MSYS2 / Git for Windows / Cygwin terminal (mintty).
//!
//! Those terminals are not Windows consoles. A program started from their
//! shell gets a pair of pipes - a Cygwin pty - as stdin and stdout, and a
//! hidden console nobody types into. The console API therefore sees no keys,
//! no mouse and the wrong window size. (Unless the shell runs programs in a
//! pseudo console, `MSYS=enable_pcon`; then there is a real console and none
//! of this is needed.)
//!
//! So when stdin is such a pty, Alis treats it like a Unix terminal: raw
//! mode through the environment's own `stty`, input decoded here from the
//! xterm escape sequences mintty sends, the size asked from the terminal.
//!
//! Started from such a shell, Alis also uses that shell for local panes.

#![cfg_attr(not(windows), allow(dead_code))]

use crate::event::{AppEvent, Events};
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

/// Alternate screen, bracketed paste.
pub const ENTER: &str = "\x1b[?1049h\x1b[2J\x1b[?2004h";
pub const LEAVE: &str = "\x1b[?2004l\x1b[0m\x1b[?25h\x1b[?1049l";
/// Clicks, drags, any motion; SGR coordinates.
pub const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";
pub const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
/// "Report the size of the text area": answered with `CSI 8 ; rows ; cols t`.
pub const ASK_SIZE: &str = "\x1b[18t";

// ---------------------------------------------------------------------------
// The environment
// ---------------------------------------------------------------------------

/// Is the terminal a Cygwin pty: stdin a terminal, but not a console?
#[cfg(windows)]
pub fn pty() -> bool {
    use std::io::IsTerminal;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleMode(handle: *mut std::ffi::c_void, mode: *mut u32) -> i32;
    }
    let stdin = std::io::stdin();
    let mut mode = 0u32;
    // SAFETY: a valid handle and a valid pointer to a u32.
    let console = unsafe { GetConsoleMode(stdin.as_raw_handle() as *mut _, &mut mode) } != 0;
    // (The standard library knows the names of msys / cygwin pty pipes.)
    !console && stdin.is_terminal() && std::io::stdout().is_terminal()
}

#[cfg(not(windows))]
pub fn pty() -> bool {
    false
}

/// The shell Alis was started from, when that is an MSYS2 / Git for
/// Windows / Cygwin shell. (Their runtime hands `SHELL` to Windows programs
/// as a Windows path.)
pub fn shell() -> Option<PathBuf> {
    if !cfg!(windows) || (std::env::var_os("MSYSTEM").is_none() && !pty()) {
        return None;
    }
    let shell = PathBuf::from(std::env::var_os("SHELL").filter(|s| !s.is_empty())?);
    [shell.clone(), shell.with_extension("exe")].into_iter().find(|p| p.is_file())
}

/// `stty`, which belongs to the environment: on its PATH, or next to the shell.
fn stty(args: &[&str]) -> Option<String> {
    let mut programs = vec![PathBuf::from("stty")];
    if let Some(dir) = std::env::var_os("SHELL").map(PathBuf::from).and_then(|s| s.parent().map(PathBuf::from)) {
        programs.push(dir.join("stty.exe"));
        // Git for Windows: SHELL is <Git>\bin\bash.exe, the tools are in <Git>\usr\bin.
        programs.push(dir.join("..").join("usr").join("bin").join("stty.exe"));
    }
    for program in programs {
        let out = Command::new(program).args(args).stdin(Stdio::inherit()).stderr(Stdio::null()).output();
        if let Ok(out) = out {
            return out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
    }
    None
}

static SAVED: OnceLock<String> = OnceLock::new();

/// Switch the pty to raw mode (no echo, no line editing, no signals).
pub fn raw_mode() -> anyhow::Result<()> {
    let saved = stty(&["-g"]).filter(|s| !s.is_empty()).ok_or_else(|| {
        anyhow::anyhow!(
            "this is an MSYS2 / Git Bash / Cygwin terminal, and its `stty` could not be run to set it up. \
             Start Alis from that environment's shell, or through winpty"
        )
    })?;
    let _ = SAVED.set(saved);
    stty(&["raw", "-echo"]).ok_or_else(|| anyhow::anyhow!("`stty raw -echo` failed"))?;
    Ok(())
}

/// Set when the terminal has gone away: there is nothing left to restore
/// (and a `stty` without a terminal only leaves a crash dump behind).
static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Put the pty back the way it was found.
pub fn restore_mode() {
    if GONE.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if let Some(saved) = SAVED.get() {
        if stty(&[saved]).is_none() {
            stty(&["sane"]);
        }
    }
}

/// Rows and columns according to the pty.
pub fn size() -> Option<(u16, u16)> {
    let text = stty(&["size"])?;
    let mut parts = text.split_whitespace().map(|n| n.parse::<u16>().ok());
    match (parts.next()??, parts.next()??) {
        (rows, cols) if rows > 0 && cols > 0 => Some((cols, rows)),
        _ => None,
    }
}

/// Read stdin and turn it into input events. When the terminal goes away
/// (its window was closed), `AppEvent::Hangup` follows.
pub fn spawn_input(events: Events) -> std::io::Result<()> {
    let (bytes_tx, bytes_rx) = channel::<Vec<u8>>();
    std::thread::Builder::new().name("stdin".into()).spawn(move || {
        use std::io::Read;
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if bytes_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    })?;
    std::thread::Builder::new().name("input".into()).spawn(move || {
        let mut parser = Parser::default();
        loop {
            // An unfinished sequence gets a moment to complete; a lone ESC
            // that stays alone is the Esc key.
            let parsed = if parser.waiting() {
                match bytes_rx.recv_timeout(Duration::from_millis(40)) {
                    Ok(bytes) => parser.feed(&bytes),
                    Err(RecvTimeoutError::Timeout) => parser.flush(),
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match bytes_rx.recv() {
                    Ok(bytes) => parser.feed(&bytes),
                    Err(_) => break,
                }
            };
            for event in parsed {
                if events.send(AppEvent::Input(event)).is_err() {
                    return;
                }
            }
        }
        GONE.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = events.send(AppEvent::Hangup);
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Input decoding
// ---------------------------------------------------------------------------

const PASTE_END: &[u8] = b"\x1b[201~";

/// Decodes what an xterm-compatible terminal sends: keys, SGR mouse
/// reports, bracketed paste, size reports.
#[derive(Default)]
pub struct Parser {
    buf: Vec<u8>,
    /// Inside a bracketed paste: the text so far.
    paste: Option<Vec<u8>>,
}

enum Step {
    /// This many bytes were one event (or something to ignore).
    Took(usize, Option<Event>),
    PasteStart(usize),
    /// The sequence is not complete yet.
    More,
}

impl Parser {
    /// Is there an unfinished escape sequence that more input may complete?
    pub fn waiting(&self) -> bool {
        self.paste.is_none() && !self.buf.is_empty()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Event> {
        self.buf.extend_from_slice(bytes);
        self.drain(false)
    }

    /// Nothing more is coming for now: decide what the leftover bytes are.
    pub fn flush(&mut self) -> Vec<Event> {
        self.drain(true)
    }

    fn drain(&mut self, last: bool) -> Vec<Event> {
        let mut out = Vec::new();
        loop {
            if let Some(paste) = &mut self.paste {
                if let Some(end) = self.buf.windows(PASTE_END.len()).position(|w| w == PASTE_END) {
                    paste.extend_from_slice(&self.buf[..end]);
                    self.buf.drain(..end + PASTE_END.len());
                    let text = String::from_utf8_lossy(paste).replace("\r\n", "\n").replace('\r', "\n");
                    self.paste = None;
                    out.push(Event::Paste(text));
                    continue;
                }
                // Keep what may be the beginning of the end marker.
                let keep = (1..PASTE_END.len().min(self.buf.len() + 1))
                    .rev()
                    .find(|n| self.buf.ends_with(&PASTE_END[..*n]))
                    .unwrap_or(0);
                let upto = self.buf.len() - keep;
                paste.extend(self.buf.drain(..upto));
                break;
            }
            if self.buf.is_empty() {
                break;
            }
            match parse(&self.buf, last) {
                Step::Took(n, event) => {
                    self.buf.drain(..n.clamp(1, self.buf.len()));
                    out.extend(event);
                }
                Step::PasteStart(n) => {
                    self.buf.drain(..n);
                    self.paste = Some(Vec::new());
                }
                Step::More => break,
            }
        }
        out
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Option<Event> {
    Some(Event::Key(KeyEvent::new(code, modifiers)))
}

fn parse(buf: &[u8], last: bool) -> Step {
    let ctrl = KeyModifiers::CONTROL;
    let none = KeyModifiers::NONE;
    match buf[0] {
        0x1b => parse_escape(buf, last),
        b'\r' => Step::Took(1, key(KeyCode::Enter, none)),
        b'\t' => Step::Took(1, key(KeyCode::Tab, none)),
        0x7f => Step::Took(1, key(KeyCode::Backspace, none)),
        0x00 => Step::Took(1, key(KeyCode::Char(' '), ctrl)),
        c @ 0x01..=0x1a => Step::Took(1, key(KeyCode::Char((c - 1 + b'a') as char), ctrl)),
        c @ 0x1c..=0x1f => Step::Took(1, key(KeyCode::Char((c - 0x1c + b'4') as char), ctrl)),
        lead => {
            let len = match lead {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return Step::Took(1, None),
            };
            if buf.len() < len {
                return if last { Step::Took(buf.len(), None) } else { Step::More };
            }
            match std::str::from_utf8(&buf[..len]).ok().and_then(|s| s.chars().next()) {
                Some(c) => {
                    let shift = if c.is_uppercase() { KeyModifiers::SHIFT } else { none };
                    Step::Took(len, key(KeyCode::Char(c), shift))
                }
                None => Step::Took(1, None),
            }
        }
    }
}

fn parse_escape(buf: &[u8], last: bool) -> Step {
    let none = KeyModifiers::NONE;
    let Some(&next) = buf.get(1) else {
        return if last { Step::Took(1, key(KeyCode::Esc, none)) } else { Step::More };
    };
    match next {
        b'[' => {
            // Parameters and intermediates, then one final byte.
            let Some(end) = buf[2..].iter().position(|b| (0x40..=0x7e).contains(b)).map(|i| i + 2) else {
                let garbage = buf.len() > 64 || buf[2..].iter().any(|b| !(0x20..=0x3f).contains(b));
                return if last || garbage { Step::Took(buf.len(), None) } else { Step::More };
            };
            let params = String::from_utf8_lossy(&buf[2..end]).into_owned();
            let fin = buf[end];
            if fin == b'M' && params.is_empty() {
                // Old-style mouse report (three more bytes): not asked for.
                return if buf.len() >= end + 4 || last { Step::Took((end + 4).min(buf.len()), None) } else { Step::More };
            }
            if fin == b'~' && params == "200" {
                return Step::PasteStart(end + 1);
            }
            Step::Took(end + 1, csi(&params, fin))
        }
        b'O' => {
            let Some(&fin) = buf.get(2) else {
                return if last { Step::Took(2, key(KeyCode::Char('O'), KeyModifiers::ALT)) } else { Step::More };
            };
            let code = match fin {
                b'A' => Some(KeyCode::Up),
                b'B' => Some(KeyCode::Down),
                b'C' => Some(KeyCode::Right),
                b'D' => Some(KeyCode::Left),
                b'H' => Some(KeyCode::Home),
                b'F' => Some(KeyCode::End),
                b'M' => Some(KeyCode::Enter),
                b'P'..=b'S' => Some(KeyCode::F(fin - b'P' + 1)),
                _ => None,
            };
            Step::Took(3, code.and_then(|c| key(c, none)))
        }
        0x1b => Step::Took(1, key(KeyCode::Esc, none)),
        _ => match parse(&buf[1..], last) {
            // ESC in front of a key: Alt.
            Step::Took(n, Some(Event::Key(k))) => Step::Took(n + 1, key(k.code, k.modifiers | KeyModifiers::ALT)),
            Step::Took(n, other) => Step::Took(n + 1, other),
            other => other,
        },
    }
}

/// xterm's modifier parameter: 1 + (1 shift, 2 alt, 4 control).
fn modifiers(param: Option<u16>) -> KeyModifiers {
    let bits = param.unwrap_or(1).saturating_sub(1);
    let mut out = KeyModifiers::NONE;
    for (bit, modifier) in [(1, KeyModifiers::SHIFT), (2, KeyModifiers::ALT), (4, KeyModifiers::CONTROL)] {
        if bits & bit != 0 {
            out |= modifier;
        }
    }
    out
}

fn csi(params: &str, fin: u8) -> Option<Event> {
    if let Some(report) = params.strip_prefix('<') {
        return mouse(report, fin);
    }
    let numbers: Vec<Option<u16>> = params.split(';').map(|p| p.parse().ok()).collect();
    let number = |i: usize| numbers.get(i).copied().flatten();
    let mods = modifiers(number(1));
    let code = match fin {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'Z' => return key(KeyCode::BackTab, KeyModifiers::SHIFT),
        b'P' | b'Q' | b'S' => KeyCode::F(fin - b'P' + 1),
        // (`CSI row ; col R` is a cursor position report, not F3.)
        b'R' if params.is_empty() => KeyCode::F(3),
        b'~' => match number(0)? {
            1 | 7 => KeyCode::Home,
            2 => KeyCode::Insert,
            3 => KeyCode::Delete,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            n @ 11..=15 => KeyCode::F((n - 10) as u8),
            n @ 17..=21 => KeyCode::F((n - 11) as u8),
            n @ 23..=24 => KeyCode::F((n - 12) as u8),
            // "modifyOtherKeys": CSI 27 ; modifier ; code ~
            27 => return other_key(number(2)?, mods),
            _ => return None,
        },
        // CSI code ; modifier u
        b'u' => return other_key(number(0)?, mods),
        // CSI 8 ; rows ; cols t: the answer to ASK_SIZE.
        b't' if number(0) == Some(8) => return Some(Event::Resize(number(2)?, number(1)?)),
        _ => return None,
    };
    key(code, mods)
}

fn other_key(code: u16, mods: KeyModifiers) -> Option<Event> {
    let code = match code {
        13 => KeyCode::Enter,
        9 => KeyCode::Tab,
        27 => KeyCode::Esc,
        8 | 127 => KeyCode::Backspace,
        c => KeyCode::Char(char::from_u32(c as u32)?),
    };
    key(code, mods)
}

/// `CSI < buttons ; column ; row M` (pressed, moved) or `m` (released).
fn mouse(report: &str, fin: u8) -> Option<Event> {
    let mut parts = report.split(';').map(|p| p.parse::<u16>().ok());
    let (bits, column, row) = (parts.next()??, parts.next()??, parts.next()??);
    let button = match bits & 3 {
        0 => Some(MouseButton::Left),
        1 => Some(MouseButton::Middle),
        2 => Some(MouseButton::Right),
        _ => None,
    };
    let kind = if bits & 64 != 0 {
        match bits & 3 {
            0 => MouseEventKind::ScrollUp,
            1 => MouseEventKind::ScrollDown,
            2 => MouseEventKind::ScrollLeft,
            _ => MouseEventKind::ScrollRight,
        }
    } else if bits & 32 != 0 {
        button.map_or(MouseEventKind::Moved, MouseEventKind::Drag)
    } else if fin == b'M' {
        MouseEventKind::Down(button?)
    } else {
        MouseEventKind::Up(button.unwrap_or(MouseButton::Left))
    };
    let mut mods = KeyModifiers::NONE;
    for (bit, modifier) in [(4, KeyModifiers::SHIFT), (8, KeyModifiers::ALT), (16, KeyModifiers::CONTROL)] {
        if bits & bit != 0 {
            mods |= modifier;
        }
    }
    Some(Event::Mouse(MouseEvent {
        kind,
        column: column.saturating_sub(1),
        row: row.saturating_sub(1),
        modifiers: mods,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|e| match e {
                Event::Key(k) => {
                    let mut name = String::new();
                    for (m, tag) in [(KeyModifiers::CONTROL, "C-"), (KeyModifiers::ALT, "A-"), (KeyModifiers::SHIFT, "S-")] {
                        if k.modifiers.contains(m) {
                            name.push_str(tag);
                        }
                    }
                    match k.code {
                        KeyCode::Char(c) => name.push(c),
                        other => name.push_str(&format!("{other:?}")),
                    }
                    name
                }
                Event::Mouse(m) => format!("{:?}@{},{}", m.kind, m.column, m.row),
                Event::Paste(text) => format!("paste({text:?})"),
                Event::Resize(cols, rows) => format!("size {cols}x{rows}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn all(bytes: &[u8]) -> Vec<String> {
        let mut p = Parser::default();
        let mut events = p.feed(bytes);
        events.extend(p.flush());
        keys(&events)
    }

    #[test]
    fn keys_as_mintty_sends_them() {
        assert_eq!(all(b"aZ\xc3\xbc\xe2\x82\xac"), ["a", "S-Z", "\u{fc}", "\u{20ac}"]);
        assert_eq!(all(b"\r\t\x7f\x1b"), ["Enter", "Tab", "Backspace", "Esc"]);
        assert_eq!(all(b"\x02\x03\x1a\x00"), ["C-b", "C-c", "C-z", "C- "]);
        assert_eq!(all(b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F"), ["Up", "Down", "Right", "Left", "Home", "End"]);
        assert_eq!(all(b"\x1bOA\x1bOP\x1bOS\x1b[15~\x1b[24~"), ["Up", "F(1)", "F(4)", "F(5)", "F(12)"]);
        assert_eq!(all(b"\x1b[2~\x1b[3~\x1b[5~\x1b[6~\x1b[1~\x1b[4~"), ["Insert", "Delete", "PageUp", "PageDown", "Home", "End"]);
        // Modifiers: 2 shift, 3 alt, 5 control.
        assert_eq!(all(b"\x1b[1;5C\x1b[1;2A\x1b[5;2~\x1b[1;3D\x1b[Z"), ["C-Right", "S-Up", "S-PageUp", "A-Left", "S-BackTab"]);
        assert_eq!(all(b"\x1bx\x1b\x02\x1b\x1b[A"), ["A-x", "C-A-b", "Esc", "Up"]);
        assert_eq!(all(b"\x1b[27;5;13~\x1b[97;6u"), ["C-Enter", "C-S-a"]);
        // Things that are not keys: cursor position and focus reports, junk.
        assert_eq!(all(b"\x1b[12;40R\x1b[I\x1b[O\x1b[?1;2cq"), ["q"]);
        assert_eq!(all(b"\x1b[8;40;132t"), ["size 132x40"]);
    }

    #[test]
    fn mouse_reports() {
        assert_eq!(
            all(b"\x1b[<0;10;5M\x1b[<32;12;5M\x1b[<0;12;5m\x1b[<2;1;1M\x1b[<35;3;4M\x1b[<64;7;8M\x1b[<65;7;8M"),
            [
                "Down(Left)@9,4",
                "Drag(Left)@11,4",
                "Up(Left)@11,4",
                "Down(Right)@0,0",
                "Moved@2,3",
                "ScrollUp@6,7",
                "ScrollDown@6,7",
            ]
        );
        let mut p = Parser::default();
        let Event::Mouse(m) = p.feed(b"\x1b[<20;2;3M").remove(0) else { panic!() };
        assert_eq!((m.kind, m.modifiers), (MouseEventKind::Down(MouseButton::Left), KeyModifiers::SHIFT | KeyModifiers::CONTROL));
    }

    #[test]
    fn sequences_split_across_reads_and_pastes() {
        let mut p = Parser::default();
        // An escape sequence arriving in pieces is one key ...
        assert!(p.feed(b"\x1b").is_empty() && p.waiting());
        assert!(p.feed(b"[1;").is_empty());
        assert_eq!(keys(&p.feed(b"5C")), ["C-Right"]);
        assert!(!p.waiting());
        // ... a lone ESC that stays alone is the Esc key.
        assert!(p.feed(b"\x1b").is_empty());
        assert_eq!(keys(&p.flush()), ["Esc"]);
        // A multi-byte character cut in half.
        assert!(p.feed(b"\xe2\x82").is_empty());
        assert_eq!(keys(&p.feed(b"\xac")), ["\u{20ac}"]);

        // Bracketed paste: one event, whatever it contains, however it arrives.
        assert!(p.feed(b"\x1b[200~line one\r\nli").is_empty());
        assert!(!p.waiting(), "a paste in progress is not a pending escape sequence");
        assert!(p.flush().is_empty());
        assert!(p.feed(b"ne \x1b[A two\x1b[20").is_empty());
        assert_eq!(keys(&p.feed(b"1~x")), ["paste(\"line one\\nline \\u{1b}[A two\")", "x"]);
        assert_eq!(all(b"\x1b[200~\x1b[201~"), ["paste(\"\")"]);
    }
}
