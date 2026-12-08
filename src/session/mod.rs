//! A terminal session: a vt100 screen fed by one of the backends.

mod charset;
pub mod native;
pub mod pty;

use crate::config::{Auth, Host, Settings, expand_tilde};
use crate::event::Events;
use crate::layout::PaneId;
use crate::vault::Secret;
use native::{Creds, NativeCmd, NativeHandle};
use portable_pty::CommandBuilder;
use pty::PtyHandle;
use std::num::NonZeroU16;
use zeroize::Zeroizing;

#[derive(Default)]
pub struct TermCallbacks {
    pub title: Option<String>,
    pub bell: bool,
    /// Answers to terminal queries (cursor position, device attributes).
    pub replies: Vec<u8>,
    /// Working directory announced by the shell (OSC 7 and friends).
    pub cwd: Option<String>,
    /// Base64 text the program asked to put on the clipboard (OSC 52).
    pub copied: Option<Vec<u8>>,
}

/// Largest OSC 52 payload accepted from a program in a pane (base64 bytes).
const MAX_COPY: usize = 2 * 1024 * 1024;

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (bytes[i], bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The directory in an OSC 7 report: `file://host/some/dir`.
pub fn cwd_from_osc7(url: &str) -> Option<String> {
    let rest = url.trim().strip_prefix("file://").unwrap_or(url.trim());
    let path = &rest[rest.find('/')?..];
    Some(percent_decode(path))
}

/// Many shells keep "user@host: ~/dir" (or just the directory) in the window
/// title. Returns the directory when the title looks like that.
pub fn cwd_from_title(title: &str) -> Option<String> {
    let is_dir = |p: &str| p.starts_with('/') || p == "~" || p.starts_with("~/");
    let title = title.trim();
    if is_dir(title) {
        return Some(title.to_string());
    }
    title
        .match_indices(':')
        .map(|(i, _)| title[i + 1..].trim_start())
        .find(|rest| is_dir(rest))
        .map(str::to_string)
}

impl vt100::Callbacks for TermCallbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        if data.len() <= MAX_COPY {
            self.copied = Some(data.to_vec());
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        let text = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
        match params {
            // OSC 7: the shell reports its working directory.
            [b"7", url] => self.cwd = cwd_from_osc7(&text(url)).or(self.cwd.take()),
            // iTerm2's variant of the same.
            [b"1337", arg] => {
                if let Some(dir) = text(arg).strip_prefix("CurrentDir=") {
                    self.cwd = Some(dir.to_string());
                }
            }
            _ => {}
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c) {
            (None, 'n') if first == 6 => {
                let (row, col) = screen.cursor_position();
                self.replies.extend(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            (None, 'n') if first == 5 => self.replies.extend(b"\x1b[0n"),
            (None, 'c') if first == 0 => self.replies.extend(b"\x1b[?62;22c"),
            (Some(b'>'), 'c') if first == 0 => self.replies.extend(b"\x1b[>1;10;0c"),
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected,
    Closed(Option<String>),
}

/// What a pane is attached to (used to duplicate / reconnect it).
#[derive(Clone)]
pub enum Target {
    Local,
    Ssh(Host),
    /// A one-off helper command such as `scp`.
    Tool(Host),
}

enum Io {
    Pty(PtyHandle),
    Native(NativeHandle),
    Dead,
}

/// Secrets waiting to be typed into the system ssh binary's prompts.
struct Autofill {
    host: String,
    password: Option<Zeroizing<String>>,
    passphrase: Option<Zeroizing<String>>,
}

/// Selected text, in visible-screen cell coordinates (row, col).
#[derive(Debug, Clone, Copy)]
pub struct Selection {
    pub start: (u16, u16),
    pub end: (u16, u16),
}

impl Selection {
    /// (start, end) ordered top-left to bottom-right, end inclusive.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        if self.start <= self.end { (self.start, self.end) } else { (self.end, self.start) }
    }

    pub fn contains(&self, row: u16, col: u16) -> bool {
        let (s, e) = self.ordered();
        (row, col) >= s && (row, col) <= e
    }
}

pub struct Session {
    pub parser: vt100::Parser<TermCallbacks>,
    pub status: Status,
    pub target: Target,
    pub title: Option<String>,
    pub rows: u16,
    pub cols: u16,
    pub selection: Option<Selection>,
    pub bell: bool,
    /// The shell's working directory, as far as it lets us know: reported
    /// with OSC 7, or read from a "user@host: dir" window title.
    pub cwd: Option<String>,
    /// The shell reports its directory itself; titles are not consulted.
    cwd_reported: bool,
    /// Text a program in the pane asked to copy to the clipboard (OSC 52).
    pub copied: Option<String>,
    /// Pass-through mode: every key (the prefix key included) goes to the
    /// program in this pane, e.g. a tmux running on the remote side.
    pub passthrough: bool,
    /// The character sets the program has selected (line drawing).
    charsets: charset::Charsets,
    io: Io,
    autofill: Option<Autofill>,
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap_or(NonZeroU16::MIN)
}

pub fn to_creds(host: &Host, secret: Option<&Secret>) -> Creds {
    let pick = |s: &str| (!s.is_empty()).then(|| Zeroizing::new(s.to_string()));
    Creds {
        host: host.clone(),
        password: secret.and_then(|s| pick(&s.password)),
        passphrase: secret.and_then(|s| pick(&s.passphrase)),
    }
}

/// Command line for the system ssh binary.
pub fn ssh_command(host: &Host, settings: &Settings) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(&settings.ssh_binary);
    if host.port != 22 {
        cmd.arg("-p");
        cmd.arg(host.port.to_string());
    }
    if host.auth == Auth::Key && !host.key_path.trim().is_empty() {
        cmd.arg("-i");
        cmd.arg(expand_tilde(host.key_path.trim()));
    }
    cmd.args(pty::split_args(&host.extra_args));
    cmd.arg(host.target());
    cmd.env("TERM", "xterm-256color");
    cmd
}

/// Command line for an scp transfer through the system binary.
pub fn scp_command(
    host: &Host,
    settings: &Settings,
    upload: bool,
    remote: &str,
    local: &str,
) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(&settings.scp_binary);
    cmd.arg("-r");
    if host.port != 22 {
        cmd.arg("-P");
        cmd.arg(host.port.to_string());
    }
    if host.auth == Auth::Key && !host.key_path.trim().is_empty() {
        cmd.arg("-i");
        cmd.arg(expand_tilde(host.key_path.trim()));
    }
    let remote = format!("{}:{}", host.target(), remote);
    let local = expand_tilde(local);
    if upload {
        cmd.arg(local);
        cmd.arg(remote);
    } else {
        cmd.arg(remote);
        cmd.arg(local);
    }
    cmd.env("TERM", "xterm-256color");
    cmd
}

impl Session {
    fn new(target: Target, rows: u16, cols: u16, scrollback: usize, io: Io, status: Status) -> Session {
        Session {
            parser: vt100::Parser::new_with_callbacks(
                nz(rows),
                nz(cols),
                scrollback,
                TermCallbacks::default(),
            ),
            status,
            target,
            title: None,
            rows,
            cols,
            selection: None,
            bell: false,
            cwd: None,
            cwd_reported: false,
            copied: None,
            passthrough: false,
            charsets: charset::Charsets::default(),
            io,
            autofill: None,
        }
    }

    /// A pane that only shows an error (the backend could not start).
    fn failed(target: Target, rows: u16, cols: u16, error: &anyhow::Error) -> Session {
        let message = format!("{error:#}");
        let mut s = Session::new(target, rows, cols, 0, Io::Dead, Status::Closed(Some(message.clone())));
        s.parser.process(format!("\x1b[31m{message}\x1b[0m\r\n").as_bytes());
        s
    }

    pub fn local_shell(pane: PaneId, rows: u16, cols: u16, settings: &Settings, events: Events) -> Session {
        let mut cmd = if !settings.shell.trim().is_empty() {
            let mut parts = pty::split_args(&settings.shell).into_iter();
            let mut cmd = CommandBuilder::new(parts.next().unwrap_or_default());
            cmd.args(parts);
            cmd
        } else if let Some(shell) = crate::msys::shell() {
            // Started from an MSYS2 / Git Bash shell: local panes get that
            // shell (as a login shell, the way their terminal starts it;
            // CHERE_INVOKING keeps it from changing the directory).
            let mut cmd = CommandBuilder::new(shell);
            cmd.args(["-l", "-i"]);
            cmd.env("CHERE_INVOKING", "1");
            cmd
        } else {
            CommandBuilder::new_default_prog()
        };
        cmd.env("TERM", "xterm-256color");
        if let Some(home) = crate::config::home_dir() {
            cmd.cwd(home);
        }
        match pty::spawn(cmd, pane, rows, cols, events) {
            Ok(h) => Session::new(Target::Local, rows, cols, settings.scrollback, Io::Pty(h), Status::Connected),
            Err(e) => Session::failed(Target::Local, rows, cols, &e),
        }
    }

    /// Run a prepared command (system ssh or scp) with optional autofill.
    pub fn system(
        pane: PaneId,
        target: Target,
        cmd: CommandBuilder,
        secret: Option<&Secret>,
        rows: u16,
        cols: u16,
        settings: &Settings,
        events: Events,
    ) -> Session {
        let host = match &target {
            Target::Ssh(h) | Target::Tool(h) => h.clone(),
            Target::Local => unreachable!("system sessions always have a host"),
        };
        let line = cmd
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        match pty::spawn(cmd, pane, rows, cols, events) {
            Ok(h) => {
                let mut s = Session::new(target, rows, cols, settings.scrollback, Io::Pty(h), Status::Connected);
                s.parser.process(format!("\x1b[2m$ {line}\x1b[0m\r\n").as_bytes());
                if settings.autofill {
                    let creds = to_creds(&host, secret);
                    if creds.password.is_some() || creds.passphrase.is_some() {
                        s.autofill = Some(Autofill {
                            host: host.host.to_lowercase(),
                            password: creds.password,
                            passphrase: creds.passphrase,
                        });
                    }
                }
                s
            }
            Err(e) => Session::failed(target, rows, cols, &e),
        }
    }

    pub fn native(
        pane: PaneId,
        host: &Host,
        secret: Option<&Secret>,
        rows: u16,
        cols: u16,
        settings: &Settings,
        rt: &tokio::runtime::Handle,
        events: Events,
    ) -> Session {
        let handle = native::spawn_shell(rt, to_creds(host, secret), pane, rows, cols, events);
        Session::new(
            Target::Ssh(host.clone()),
            rows,
            cols,
            settings.scrollback,
            Io::Native(handle),
            Status::Connecting,
        )
    }

    pub fn is_alive(&self) -> bool {
        !matches!(self.status, Status::Closed(_))
    }

    /// Send user input to the remote side.
    pub fn write(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match &self.io {
            Io::Pty(h) => h.write(data),
            Io::Native(h) => h.send(NativeCmd::Data(data.to_vec())),
            Io::Dead => {}
        }
    }

    /// User keystrokes/paste: also snaps the view back to the live screen.
    pub fn input(&mut self, data: &[u8]) {
        if self.parser.screen().scrollback() != 0 {
            self.parser.screen_mut().set_scrollback(0);
        }
        self.selection = None;
        self.write(data);
    }

    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.parser.screen().bracketed_paste() {
            // Strip the end marker so pasted text cannot break out.
            let clean = text.replace("\x1b[201~", "");
            self.input(format!("\x1b[200~{clean}\x1b[201~").as_bytes());
        } else {
            self.input(text.as_bytes());
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if rows == 0 || cols == 0 || (rows == self.rows && cols == self.cols) {
            return;
        }
        self.rows = rows;
        self.cols = cols;
        self.selection = None;
        self.parser.set_size(nz(rows), nz(cols));
        match &self.io {
            Io::Pty(h) => h.resize(rows, cols),
            Io::Native(h) => h.send(NativeCmd::Resize { cols, rows }),
            Io::Dead => {}
        }
    }

    /// Feed backend output into the terminal emulator.
    pub fn feed(&mut self, data: &[u8]) {
        self.parser.process(&self.charsets.translate(data));
        let cb = self.parser.callbacks_mut();
        let replies = std::mem::take(&mut cb.replies);
        if let Some(dir) = cb.cwd.take() {
            self.cwd = Some(dir);
            self.cwd_reported = true;
        }
        if let Some(data) = cb.copied.take() {
            use base64::Engine;
            use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
            let bytes = STANDARD.decode(&data).or_else(|_| STANDARD_NO_PAD.decode(&data));
            self.copied = bytes.ok().map(|b| String::from_utf8_lossy(&b).into_owned());
        }
        if let Some(title) = cb.title.take() {
            if !self.cwd_reported {
                if let Some(dir) = cwd_from_title(&title) {
                    self.cwd = Some(dir);
                }
            }
            self.title = Some(title);
        }
        if std::mem::take(&mut cb.bell) {
            self.bell = true;
        }
        if !replies.is_empty() {
            self.write(&replies);
        }
        self.selection = None;
        if self.autofill.is_some() {
            self.try_autofill();
        }
    }

    /// Text on the cursor's line, left of the cursor.
    fn prompt_line(&self) -> String {
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        screen.contents_between(row, 0, row, col)
    }

    /// Answer the ssh binary's password / passphrase prompt once.
    fn try_autofill(&mut self) {
        let line = self.prompt_line().trim().to_lowercase();
        if !line.ends_with(':') {
            return;
        }
        let Some(fill) = self.autofill.as_mut() else { return };
        let answer = if line.starts_with("enter passphrase for") {
            fill.passphrase.take()
        } else if line.ends_with("password:") {
            // "user@host's password:" — make sure it is *this* host asking
            // (and not, say, a jump host in front of it).
            let for_other_host = line.contains('@') && !line.contains(&fill.host);
            if for_other_host { None } else { fill.password.take() }
        } else {
            None
        };
        if fill.password.is_none() && fill.passphrase.is_none() {
            self.autofill = None;
        }
        if let Some(secret) = answer {
            let mut bytes = Zeroizing::new(secret.as_bytes().to_vec());
            bytes.push(b'\r');
            self.write(&bytes);
        }
    }

    pub fn scroll(&mut self, delta: isize) {
        let screen = self.parser.screen_mut();
        let cur = screen.scrollback() as isize;
        screen.set_scrollback((cur + delta).max(0) as usize);
        self.selection = None;
    }

    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let ((r0, c0), (r1, c1)) = sel.ordered();
        let text = self.parser.screen().contents_between(r0, c0, r1, c1 + 1);
        (!text.is_empty()).then_some(text)
    }

    pub fn mark_closed(&mut self, error: Option<String>) {
        if !self.is_alive() {
            return;
        }
        let note = match &error {
            Some(e) => format!("\r\n\x1b[0;31m[session ended: {e}]\x1b[0m\r\n"),
            None => "\r\n\x1b[0;2m[session ended]\x1b[0m\r\n".to_string(),
        };
        self.parser.process(note.as_bytes());
        self.status = Status::Closed(error);
        self.autofill = None;
        // Keep a PTY handle around so trailing output still arrives; a native
        // task has already finished.
        if matches!(self.io, Io::Native(_)) {
            self.io = Io::Dead;
        }
    }

    pub fn label(&self) -> String {
        match &self.target {
            Target::Local => "local shell".to_string(),
            Target::Ssh(h) => h.name.clone(),
            Target::Tool(h) => format!("scp {}", h.name),
        }
    }
}

/// Start an SSH session for `host` using its configured backend.
pub fn open_ssh(
    pane: PaneId,
    host: &Host,
    secret: Option<&Secret>,
    rows: u16,
    cols: u16,
    settings: &Settings,
    rt: &tokio::runtime::Handle,
    events: Events,
) -> Session {
    match host.backend {
        crate::config::Backend::Native => {
            Session::native(pane, host, secret, rows, cols, settings, rt, events)
        }
        crate::config::Backend::System => Session::system(
            pane,
            Target::Ssh(host.clone()),
            ssh_command(host, settings),
            secret,
            rows,
            cols,
            settings,
            events,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_directory_from_title_and_osc7() {
        assert_eq!(cwd_from_title("deploy@web1: ~/src/app").as_deref(), Some("~/src/app"));
        assert_eq!(cwd_from_title("root@box:~").as_deref(), Some("~"));
        assert_eq!(cwd_from_title("deploy@web1:/var/log/my app").as_deref(), Some("/var/log/my app"));
        assert_eq!(cwd_from_title("/etc/nginx").as_deref(), Some("/etc/nginx"));
        assert_eq!(cwd_from_title("ssh: deploy@web1:/srv").as_deref(), Some("/srv"));
        assert_eq!(cwd_from_title("vim notes.txt"), None);
        assert_eq!(cwd_from_title("htop"), None);
        assert_eq!(cwd_from_title("12:30 lunch"), None);

        assert_eq!(cwd_from_osc7("file://web1/home/deploy/my%20app").as_deref(), Some("/home/deploy/my app"));
        assert_eq!(cwd_from_osc7("file:///srv/www").as_deref(), Some("/srv/www"));
        assert_eq!(cwd_from_osc7("/tmp/x").as_deref(), Some("/tmp/x"));
        assert_eq!(cwd_from_osc7("file://web1"), None);

        // Fed through the emulator: a title is a hint, OSC 7 is authoritative.
        let mut s = Session::new(Target::Local, 24, 80, 0, Io::Dead, Status::Connected);
        s.feed(b"\x1b]0;deploy@web1: ~/one\x07");
        assert_eq!(s.cwd.as_deref(), Some("~/one"));
        s.feed(b"\x1b]0;vim\x07");
        assert_eq!(s.cwd.as_deref(), Some("~/one"), "an unrelated title keeps the last directory");
        s.feed(b"\x1b]7;file://web1/srv/two\x1b\\");
        assert_eq!(s.cwd.as_deref(), Some("/srv/two"));
        s.feed(b"\x1b]0;deploy@web1: ~/three\x07");
        assert_eq!(s.cwd.as_deref(), Some("/srv/two"));

        // OSC 52 from a program in the pane.
        s.feed(b"\x1b]52;c;aGVsbG8gd29ybGQ=\x07");
        assert_eq!(s.copied.take().as_deref(), Some("hello world"));
    }
}
