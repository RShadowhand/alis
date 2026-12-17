//! End-to-end tests: drive the real `App` headlessly against an in-process
//! SSH + SFTP server (and, where available, the system `ssh` binary).

use crate::app::{App, Modal, PaneKind, Place, What};
use crate::config::{Auth, Backend, Config, Host};
use crate::event::AppEvent;
use crate::session::Status;
use crate::sftp::Which;
use crate::ui;
use crate::vault::{Secret, Vault};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use russh::server::{Auth as ServerAuth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, Status as SftpStatus,
    StatusCode, Version,
};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const USER: &str = "tester";
const PASSWORD: &str = "s3cret-pw";

// ---------------------------------------------------------------------------
// Test server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TestServer {
    root: PathBuf,
}

impl russh::server::Server for TestServer {
    type Handler = Conn;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Conn {
        Conn { root: self.root.clone(), channels: HashMap::new(), shells: Vec::new() }
    }
}

struct Conn {
    root: PathBuf,
    channels: HashMap<ChannelId, Channel<Msg>>,
    shells: Vec<ChannelId>,
}

impl russh::server::Handler for Conn {
    type Error = anyhow::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<ServerAuth, Self::Error> {
        if user == USER && password == PASSWORD {
            return Ok(ServerAuth::Accept);
        }
        // Like OpenSSH: a wrong password may be retried.
        Ok(ServerAuth::Reject {
            proceed_with_methods: Some(russh::MethodSet::from(&[russh::MethodKind::Password][..])),
            partial_success: false,
        })
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        _key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<ServerAuth, Self::Error> {
        Ok(if user == USER { ServerAuth::Accept } else { ServerAuth::reject() })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _cols: u32,
        _rows: u32,
        _pw: u32,
        _ph: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
        self.shells.push(channel);
        session.channel_success(channel)?;
        session.data(channel, b"welcome-native\r\n$ ".to_vec())?;
        Ok(())
    }

    async fn data(&mut self, channel: ChannelId, data: &[u8], session: &mut Session) -> Result<(), Self::Error> {
        // Echo, like a tty would (but leave the sftp channel alone).
        if self.shells.contains(&channel) {
            session.data(channel, data.to_vec())?;
        }
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        match (name, self.channels.remove(&channel_id)) {
            ("sftp", Some(channel)) => {
                session.channel_success(channel_id)?;
                let fs = Fs { root: self.root.clone(), listed: HashMap::new(), files: HashMap::new(), next: 0 };
                russh_sftp::server::run(channel.into_stream(), fs).await;
            }
            _ => session.channel_failure(channel_id)?,
        }
        Ok(())
    }
}

/// Minimal SFTP server over a real directory.
struct Fs {
    root: PathBuf,
    listed: HashMap<String, bool>,
    files: HashMap<String, std::fs::File>,
    next: u32,
}

fn ok(id: u32) -> SftpStatus {
    SftpStatus { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en".into() }
}

fn handle_name(handle: &SftpHandle) -> String {
    String::from_utf8_lossy(handle.as_bytes()).into_owned()
}

impl Fs {
    fn real(&self, path: &str) -> PathBuf {
        let mut out = self.root.clone();
        for part in path.split('/').filter(|p| !p.is_empty() && *p != "." && *p != "..") {
            out.push(part);
        }
        out
    }

    fn attrs(&self, id: u32, path: &str) -> Result<Attrs, StatusCode> {
        let md = std::fs::metadata(self.real(path)).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&md) })
    }
}

fn io<T>(r: std::io::Result<T>) -> Result<T, StatusCode> {
    r.map_err(|_| StatusCode::Failure)
}

impl russh_sftp::server::Handler for Fs {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _version: u32, _ext: HashMap<String, String>) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let mut parts: Vec<&str> = Vec::new();
        for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if part == ".." {
                parts.pop();
            } else {
                parts.push(part);
            }
        }
        Ok(Name { id, files: vec![File::dummy(format!("/{}", parts.join("/")))] })
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        if !self.real(&path).is_dir() {
            return Err(StatusCode::NoSuchFile);
        }
        self.listed.insert(path.clone(), false);
        Ok(Handle { id, handle: path.into() })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let path = handle_name(&handle);
        if self.listed.insert(path.clone(), true) != Some(false) {
            return Err(StatusCode::Eof);
        }
        let mut files = Vec::new();
        for e in io(std::fs::read_dir(self.real(&path)))? {
            let e = io(e)?;
            let md = io(e.metadata())?;
            files.push(File::new(e.file_name().to_string_lossy().into_owned(), FileAttributes::from(&md)));
        }
        Ok(Name { id, files })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<SftpStatus, Self::Error> {
        let name = handle_name(&handle);
        self.files.remove(&name);
        self.listed.remove(&name);
        Ok(ok(id))
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(pflags.contains(OpenFlags::READ))
            .write(pflags.contains(OpenFlags::WRITE))
            .create(pflags.contains(OpenFlags::CREATE))
            .truncate(pflags.contains(OpenFlags::TRUNCATE));
        let file = opts.open(self.real(&filename)).map_err(|_| StatusCode::NoSuchFile)?;
        self.next += 1;
        let handle = format!("file-{}", self.next);
        self.files.insert(handle.clone(), file);
        Ok(Handle { id, handle: handle.into() })
    }

    async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Result<Data, Self::Error> {
        let file = self.files.get_mut(&handle_name(&handle)).ok_or(StatusCode::Failure)?;
        io(file.seek(SeekFrom::Start(offset)))?;
        let mut data = vec![0u8; len.min(64 * 1024) as usize];
        let n = io(file.read(&mut data))?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        data.truncate(n);
        Ok(Data { id, data })
    }

    async fn write(&mut self, id: u32, handle: SftpHandle, offset: u64, data: Vec<u8>) -> Result<SftpStatus, Self::Error> {
        let file = self.files.get_mut(&handle_name(&handle)).ok_or(StatusCode::Failure)?;
        io(file.seek(SeekFrom::Start(offset)))?;
        io(file.write_all(&data))?;
        Ok(ok(id))
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        self.attrs(id, &path)
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        self.attrs(id, &path)
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let file = self.files.get(&handle_name(&handle)).ok_or(StatusCode::Failure)?;
        let md = io(file.metadata())?;
        Ok(Attrs { id, attrs: FileAttributes::from(&md) })
    }

    async fn mkdir(&mut self, id: u32, path: String, _attrs: FileAttributes) -> Result<SftpStatus, Self::Error> {
        io(std::fs::create_dir(self.real(&path)))?;
        Ok(ok(id))
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<SftpStatus, Self::Error> {
        io(std::fs::remove_file(self.real(&filename)))?;
        Ok(ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<SftpStatus, Self::Error> {
        io(std::fs::remove_dir(self.real(&path)))?;
        Ok(ok(id))
    }

    async fn rename(&mut self, id: u32, oldpath: String, newpath: String) -> Result<SftpStatus, Self::Error> {
        io(std::fs::rename(self.real(&oldpath), self.real(&newpath)))?;
        Ok(ok(id))
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Env {
    app: App,
    rx: Receiver<AppEvent>,
    dir: PathBuf,
    port: u16,
    _rt: tokio::runtime::Runtime,
}

/// One line of the screen as (text, text of the cells in the colour of a
/// shortcut key).
fn lit_row(buf: &ratatui::buffer::Buffer, y: u16) -> (String, String) {
    use ratatui::style::{Color, Modifier};
    let cells = (0..buf.area.width).map(|x| &buf[(x, y)]);
    let lit = cells.clone().filter(|c| c.fg == Color::Yellow && c.modifier.contains(Modifier::BOLD));
    (cells.map(|c| c.symbol()).collect(), lit.map(|c| c.symbol()).collect())
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("alis-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup(tag: &str, with_server: bool) -> Env {
    let dir = temp_dir(tag);
    std::fs::create_dir_all(dir.join("remote/sub")).unwrap();
    std::fs::create_dir_all(dir.join("local")).unwrap();
    std::fs::write(dir.join("remote/remote.txt"), b"remote file contents\n").unwrap();
    std::fs::write(dir.join("remote/sub/nested.txt"), b"nested\n").unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let mut port = 0;
    if with_server {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        port = std_listener.local_addr().unwrap().port();
        std_listener.set_nonblocking(true).unwrap();
        let root = dir.join("remote");
        rt.spawn(async move {
            let key = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
            let config = russh::server::Config {
                auth_rejection_time: Duration::from_millis(50),
                auth_rejection_time_initial: Some(Duration::ZERO),
                keys: vec![key],
                ..Default::default()
            };
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            let mut server = TestServer { root };
            let _ = server.run_on_socket(Arc::new(config), &listener).await;
        });
    }
    let (tx, rx) = channel();
    let vault = Vault::new(dir.join("vault.json"));
    let mut app = App::new(Config::default(), vault, rt.handle().clone(), tx);
    // Never touch the clipboard of whoever runs the tests.
    app.system_clipboard = false;
    Env { app, rx, dir, port, _rt: rt }
}

impl Env {
    fn host(&self, backend: Backend) -> Host {
        Host {
            id: "host-1".into(),
            name: "testbox".into(),
            host: "127.0.0.1".into(),
            port: self.port,
            user: USER.into(),
            backend,
            auth: Auth::Password,
            key_path: String::new(),
            extra_args: String::new(),
            description: String::new(),
            has_secret: true,
        }
    }

    /// The file browser's line of keys as (text, text of the highlighted cells).
    fn file_hints(&mut self) -> (String, String) {
        let buf = self.buffer(110);
        let row = (0..buf.area.height).find(|y| lit_row(&buf, *y).0.contains("Tab side"));
        lit_row(&buf, row.expect("the file browser lists its keys"))
    }

    /// The bottom line as (text, text of the highlighted cells).
    fn status_bar(&mut self, width: u16) -> (String, String) {
        let buf = self.buffer(width);
        lit_row(&buf, buf.area.height - 1)
    }

    /// What is drawn, colours included.
    fn buffer(&mut self, width: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, 34)).unwrap();
        terminal.draw(|f| ui::draw(f, &mut self.app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn screen(&mut self) -> String {
        let buf = self.buffer(110);
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Process events (redrawing like the real loop) until `done` holds.
    fn pump(&mut self, what: &str, mut done: impl FnMut(&mut Env) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let _ = self.screen();
            if done(self) {
                return;
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for: {what}\n--- screen ---\n{}", self.screen());
            }
            if let Ok(ev) = self.rx.recv_timeout(Duration::from_millis(50)) {
                self.app.handle(ev);
                while let Ok(ev) = self.rx.try_recv() {
                    self.app.handle(ev);
                }
            }
        }
    }

    fn key(&mut self, code: KeyCode) {
        self.app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn click(&mut self, button: MouseButton, x: u16, y: u16) {
        self.app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(button),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }

    /// Open a shell on the test server and wait until it is logged in.
    fn connect(&mut self) {
        self.store_password();
        let host = self.host(Backend::Native);
        self.app.open_host(host, Place::NewTab, What::Shell);
        self.accept_host_key_once();
        self.pump("shell banner", |e| e.screen().contains("welcome-native"));
    }

    fn folder_names(&self) -> Vec<String> {
        self.app.rows().iter().map(|r| format!("{}{}", "  ".repeat(r.depth), r.name)).collect()
    }

    fn ctrl(&mut self, c: char) {
        self.app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    /// Answer the "unknown host key" dialog with "once" (never touches the
    /// user's real known_hosts file).
    fn accept_host_key_once(&mut self) {
        self.pump("host key prompt", |e| matches!(e.app.modals.last(), Some(Modal::Confirm(_))));
        assert!(self.screen().contains("fingerprint"), "host key dialog shows the fingerprint");
        self.key(KeyCode::Char('o'));
    }

    fn store_password(&mut self) {
        self.app.vault.create("master-pw").unwrap();
        self.app
            .vault
            .set("host-1", Secret { password: PASSWORD.into(), passphrase: String::new() })
            .unwrap();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn local_pty_output_is_rendered() {
    let mut env = setup("pty", false);
    env.app.config.settings.shell = if cfg!(windows) {
        "cmd /c echo hello-from-pty".into()
    } else {
        "sh -c 'echo hello-from-pty'".into()
    };
    env.app.open_local(Place::NewTab);
    env.pump("pty output", |e| e.screen().contains("hello-from-pty"));
    env.pump("pty exit", |e| e.screen().contains("closed"));
}

#[test]
fn native_ssh_with_vault_autologin_splits_and_sftp() {
    let mut env = setup("native", true);
    env.store_password();
    env.app.vault.lock();
    let host = env.host(Backend::Native);

    // Connecting to a host with a stored secret asks for the master password.
    env.app.open_host(host.clone(), Place::NewTab, What::Shell);
    assert!(env.screen().contains("Unlock password vault"));
    env.type_text("wrong");
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("wrong master password"));
    env.type_text("master-pw");
    env.key(KeyCode::Enter);
    assert!(env.app.vault.is_unlocked());

    env.accept_host_key_once();
    // No password prompt: the vault supplied it.
    env.pump("shell banner", |e| e.screen().contains("welcome-native"));
    assert!(env.app.modals.is_empty());
    env.type_text("ping-123");
    env.pump("echo", |e| e.screen().contains("ping-123"));

    // tmux-style split: prefix then '|' opens a second session to the host.
    env.ctrl('b');
    env.key(KeyCode::Char('|'));
    env.accept_host_key_once();
    env.pump("second pane", |e| e.screen().matches("welcome-native").count() == 2);
    assert_eq!(env.app.tabs.len(), 1);
    assert_eq!(env.app.tabs[0].root.panes().len(), 2);

    // Mouse: clicking the first pane focuses it.
    let (first, _, inner) = env.app.geom.panes[0];
    env.app.on_mouse(ratatui::crossterm::event::MouseEvent {
        kind: ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
        column: inner.x + 2,
        row: inner.y + 2,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(env.app.focused_pane(), Some(first));

    // SFTP browser in a new tab.
    env.app.open_host(host, Place::NewTab, What::Files);
    env.accept_host_key_once();
    let pane = env.app.focused_pane().unwrap();
    let local = env.dir.join("local");
    env.pump("remote listing", |e| match e.app.panes.get(&pane) {
        Some(PaneKind::Files(b)) => b.status == Status::Connected && b.remote.entries.iter().any(|x| x.name == "remote.txt"),
        _ => false,
    });
    assert!(env.screen().contains("remote.txt"));

    // Its keys are listed in colour - as long as it is the pane they go to.
    let (text, lit) = env.file_hints();
    assert!(text.contains("Tab side  Enter open/copy  c copy\u{2192}other side  g go to"), "{text}");
    assert!(lit.starts_with("TabEntercg"), "{lit}");
    env.app.focus = crate::app::Focus::Sidebar;
    assert_eq!(env.file_hints().1, "");
    env.app.focus = crate::app::Focus::Pane;

    // Filter and sort the remote listing from the keyboard.
    let remote_names = |e: &Env| match e.app.panes.get(&pane) {
        Some(PaneKind::Files(b)) => b.remote.entries.iter().map(|x| x.name.clone()).collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    env.key(KeyCode::Char('/'));
    env.type_text("SUB");
    // (The test server's home is its root, so there is no ".." entry.)
    assert_eq!(remote_names(&env), ["sub"]);
    assert!(env.screen().contains("/SUB  1 of 2"));
    env.key(KeyCode::Esc);
    assert_eq!(remote_names(&env), ["sub", "remote.txt"]);
    env.key(KeyCode::Char('s'));
    assert!(env.screen().contains("Size \u{25be}"), "{}", env.screen());
    // Clicking the "Name" column header sorts by name again.
    let header = env.app.geom.file_headers.iter().find(|h| h.1 == Which::Remote).unwrap().3;
    env.click(MouseButton::Left, header.x + 1, header.y);
    assert!(env.screen().contains("Name \u{25b4}"));

    // The pointer passing over the other side does not make it the active
    // one (copy / delete would hit the wrong files); the wheel scrolls it
    // all the same. Only a click switches sides.
    let side = |e: &Env| match e.app.panes.get(&pane) {
        Some(PaneKind::Files(b)) => (b.active, b.local.sel),
        _ => panic!(),
    };
    let local_list = env.app.geom.files.iter().find(|f| f.0 == pane && f.1 == Which::Local).unwrap().2;
    let over_local = |env: &mut Env, kind| {
        env.app.on_mouse(MouseEvent { kind, column: local_list.x + 2, row: local_list.y + 1, modifiers: KeyModifiers::NONE })
    };
    assert_eq!(side(&env), (Which::Remote, 0));
    over_local(&mut env, MouseEventKind::Moved);
    over_local(&mut env, MouseEventKind::Up(MouseButton::Left));
    over_local(&mut env, MouseEventKind::Drag(MouseButton::Left));
    assert_eq!(side(&env), (Which::Remote, 0), "hovering must not switch sides");
    over_local(&mut env, MouseEventKind::ScrollDown);
    assert_eq!(side(&env).0, Which::Remote, "nor does the wheel");
    assert!(side(&env).1 > 0, "but it scrolls the side under the pointer");
    over_local(&mut env, MouseEventKind::Down(MouseButton::Left));
    assert_eq!(side(&env), (Which::Local, 1), "a click does, and selects the row");
    let remote_list = env.app.geom.files.iter().find(|f| f.0 == pane && f.1 == Which::Remote).unwrap().2;
    env.click(MouseButton::Left, remote_list.x + 2, remote_list.y);
    assert_eq!(side(&env).0, Which::Remote);

    // Download a file, then a directory.
    for name in ["remote.txt", "sub"] {
        let Some(PaneKind::Files(b)) = env.app.panes.get_mut(&pane) else { panic!() };
        b.load_local(&local.to_string_lossy());
        b.active = Which::Remote;
        b.remote.sel = b.remote.entries.iter().position(|e| e.name == name).unwrap();
        env.key(KeyCode::Char('c'));
        env.pump("download", |e| match e.app.panes.get(&pane) {
            Some(PaneKind::Files(b)) => !b.busy && b.message.starts_with("Downloaded"),
            _ => false,
        });
    }
    assert_eq!(std::fs::read(local.join("remote.txt")).unwrap(), b"remote file contents\n");
    assert_eq!(std::fs::read(local.join("sub/nested.txt")).unwrap(), b"nested\n");

    // Upload a file.
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(local.join("upload.bin"), &payload).unwrap();
    {
        let Some(PaneKind::Files(b)) = env.app.panes.get_mut(&pane) else { panic!() };
        b.load_local(&local.to_string_lossy());
        b.active = Which::Local;
        b.local.sel = b.local.entries.iter().position(|e| e.name == "upload.bin").unwrap();
    }
    env.key(KeyCode::F(5));
    env.pump("upload", |e| match e.app.panes.get(&pane) {
        Some(PaneKind::Files(b)) => !b.busy && b.message.starts_with("Uploaded"),
        _ => false,
    });
    assert_eq!(std::fs::read(env.dir.join("remote/upload.bin")).unwrap(), payload);

    // Remote mkdir + delete through the dialogs.
    {
        let Some(PaneKind::Files(b)) = env.app.panes.get_mut(&pane) else { panic!() };
        b.active = Which::Remote;
    }
    env.key(KeyCode::Char('m'));
    env.type_text("newdir");
    env.key(KeyCode::Enter);
    env.pump("mkdir", |e| e.dir.join("remote/newdir").is_dir());
    env.pump("listing shows newdir", |e| match e.app.panes.get(&pane) {
        Some(PaneKind::Files(b)) => b.remote.entries.iter().any(|x| x.name == "newdir"),
        _ => false,
    });
    {
        let Some(PaneKind::Files(b)) = env.app.panes.get_mut(&pane) else { panic!() };
        b.remote.sel = b.remote.entries.iter().position(|e| e.name == "newdir").unwrap();
    }
    env.key(KeyCode::Char('d'));
    env.key(KeyCode::Char('y'));
    env.pump("rmdir", |e| !e.dir.join("remote/newdir").exists());
}

#[test]
fn native_ssh_prompts_when_no_password_is_stored() {
    let mut env = setup("prompt", true);
    let mut host = env.host(Backend::Native);
    host.has_secret = false;
    env.app.open_host(host, Place::NewTab, What::Shell);
    env.accept_host_key_once();
    env.pump("password prompt", |e| matches!(e.app.modals.last(), Some(Modal::Form(_))));
    assert!(env.screen().contains("password"));
    env.type_text("not-the-password");
    env.key(KeyCode::Enter);
    env.pump("second prompt", |e| {
        matches!(e.app.modals.last(), Some(Modal::Form(_))) && e.screen().contains("Permission denied")
    });
    env.type_text(PASSWORD);
    env.key(KeyCode::Enter);
    env.pump("shell banner", |e| e.screen().contains("welcome-native"));
}

#[test]
fn native_ssh_key_file_with_passphrase() {
    let mut env = setup("key", true);
    let key = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
    let encrypted = key.encrypt(&mut rand::rng(), "key-pass").unwrap();
    let pem = encrypted.to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap();
    let key_path = env.dir.join("id_test");
    std::fs::write(&key_path, pem.as_bytes()).unwrap();

    let mut host = env.host(Backend::Native);
    host.auth = Auth::Key;
    host.key_path = key_path.to_string_lossy().into_owned();
    host.has_secret = false;
    env.app.open_host(host, Place::NewTab, What::Shell);
    env.accept_host_key_once();
    env.pump("passphrase prompt", |e| matches!(e.app.modals.last(), Some(Modal::Form(_))));
    assert!(env.screen().contains("passphrase"));
    env.type_text("key-pass");
    env.key(KeyCode::Enter);
    env.pump("shell banner", |e| e.screen().contains("welcome-native"));
}

/// Drives the real OpenSSH client through a PTY and checks that the stored
/// password is typed into its prompt. Skipped when no `ssh` is installed.
#[test]
fn system_ssh_binary_with_password_autofill() {
    let available = std::process::Command::new("ssh").arg("-V").output().is_ok();
    if !available {
        eprintln!("ssh binary not found; skipping");
        return;
    }
    let mut env = setup("system", true);
    env.store_password();
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut host = env.host(Backend::System);
    host.extra_args = format!(
        "-F none -o StrictHostKeyChecking=no -o UserKnownHostsFile={null} \
         -o PreferredAuthentications=password -o PubkeyAuthentication=no -o NumberOfPasswordPrompts=1"
    );
    env.app.open_host(host, Place::NewTab, What::Shell);
    env.pump("shell via system ssh", |e| e.screen().contains("welcome-native"));
    env.type_text("via-binary");
    env.pump("echo", |e| e.screen().matches("via-binary").count() >= 1);
    assert!(!env.screen().contains(PASSWORD), "the password must never be echoed on screen");
}

#[test]
fn sidebar_add_host_persists_password_in_vault() {
    let mut env = setup("form", false);
    env.app.config.file = Some(env.dir.join("config.json"));
    env.key(KeyCode::Char('a'));
    assert!(env.screen().contains("New connection"));
    env.type_text("web1");
    env.key(KeyCode::Tab);
    env.type_text("192.0.2.10");
    for _ in 0..6 {
        env.key(KeyCode::Tab);
    }
    env.type_text("hunter2");
    assert!(!env.screen().contains("hunter2"), "password field must be masked");
    env.key(KeyCode::Enter);
    // No vault yet: we are asked to create one.
    assert!(env.screen().contains("Create password vault"));
    env.type_text("m");
    env.key(KeyCode::Tab);
    env.type_text("m");
    env.key(KeyCode::Enter);
    assert!(env.app.modals.is_empty(), "{}", env.screen());

    let saved = std::fs::read_to_string(env.dir.join("config.json")).unwrap();
    assert!(saved.contains("192.0.2.10") && !saved.contains("hunter2"));
    let vault_raw = std::fs::read_to_string(env.dir.join("vault.json")).unwrap();
    assert!(!vault_raw.contains("hunter2"));
    let host = match &env.app.config.nodes[0] {
        crate::config::Node::Host(h) => h.clone(),
        _ => panic!("expected a host"),
    };
    assert!(host.has_secret);
    assert_eq!(env.app.vault.get(&host.id).unwrap().password, "hunter2");
    assert!(env.screen().contains("web1"));
    let _ = Path::new("");
}

/// Item 1 of the nested-tmux problem: with pass-through on, the prefix key
/// reaches the pane. Also: synchronized input and right-click paste.
#[test]
fn passthrough_synchronized_input_and_right_click_paste() {
    let mut env = setup("input", true);
    env.connect();

    // Nothing going on: the first prefix keys, then what works without it.
    env.app.status = None;
    let (text, lit) = env.status_bar(260);
    let idle = " Ctrl+B then:  | - split  arrows focus  x close  z zoom  S sync  f sftp  t sidebar  ? help  \u{2502}  \
                F12 pass-through (nested tmux)  wheel scrollback  drag copy  right-click paste";
    assert_eq!(text.trim_end(), idle);
    assert_eq!(lit, "Ctrl+B| -arrowsxzSft?F12wheeldragright-click");

    env.key(KeyCode::F(12));
    assert!(env.screen().contains("PASS-THROUGH"));
    env.app.status = None;
    let (text, lit) = env.status_bar(260);
    assert!(text.contains("Ctrl+B included (tmux, screen ...)  F12 returns the keys to Alis"), "{text}");
    assert_eq!(lit, "F12");
    // In a narrow window the message is shortened, not dropped.
    let (text, _) = env.status_bar(50);
    assert!(text.starts_with(" PASS-THROUGH: every key") && text.trim_end().ends_with('\u{2026}'), "{text}");
    env.ctrl('b');
    assert!(!env.app.prefix_armed, "the prefix must go to the pane");
    env.key(KeyCode::Char('x')); // would be "close pane" after a prefix
    assert!(env.app.modals.is_empty());
    env.type_text("in-tmux");
    env.pump("keys echoed", |e| e.screen().contains("xin-tmux"));
    env.key(KeyCode::F(12));
    assert!(!env.screen().contains("PASS-THROUGH"));

    // Back to normal: the prefix works again and splits the pane.
    env.ctrl('b');
    assert!(env.app.prefix_armed);
    env.key(KeyCode::Char('|'));
    env.accept_host_key_once();
    env.pump("second pane", |e| e.screen().matches("welcome-native").count() == 2);

    // Synchronized input: one keystroke, both panes.
    env.ctrl('b');
    env.key(KeyCode::Char('S'));
    assert_eq!(env.screen().matches("[SYNC]").count(), 3, "tab label + two pane titles");
    env.app.status = None;
    let (text, lit) = env.status_bar(260);
    assert!(text.starts_with(" SYNC: typing goes to all terminal panes of this tab  Ctrl+B S turns it off"), "{text}");
    assert_eq!(lit, "Ctrl+B SCtrl+B ?F12");
    env.type_text("to-everyone");
    env.pump("typed into both", |e| e.screen().matches("to-everyone").count() == 2);

    // Right-click pastes (into both panes while synchronized).
    env.app.last_copy = "pasted-text".into();
    let (first, _, inner) = env.app.geom.panes[0];
    env.click(MouseButton::Right, inner.x + 1, inner.y + 1);
    env.pump("pasted into both", |e| e.screen().matches("pasted-text").count() == 2);
    assert_eq!(env.app.focused_pane(), Some(first));

    // Without synchronization only the clicked pane gets it.
    env.ctrl('b');
    env.key(KeyCode::Char('S'));
    env.app.last_copy = "just-one".into();
    let (second, _, inner) = env.app.geom.panes[1];
    env.click(MouseButton::Right, inner.x + 1, inner.y + 1);
    env.pump("pasted into one", |e| e.screen().contains("just-one"));
    assert_eq!(env.app.focused_pane(), Some(second));
    assert_eq!(env.screen().matches("just-one").count(), 1);
}

#[test]
fn sidebar_folders_can_be_created_and_moved() {
    let mut env = setup("folders", false);
    env.app.config.file = Some(env.dir.join("config.json"));

    env.key(KeyCode::Char('n'));
    assert!(env.screen().contains("New folder"));
    env.type_text("alpha");
    env.key(KeyCode::Enter);
    // With "alpha" selected a second folder must still land on the top level.
    env.key(KeyCode::Char('n'));
    env.type_text("beta");
    env.key(KeyCode::Enter);
    assert_eq!(env.folder_names(), ["alpha", "beta"]);

    // A connection added while a folder is selected goes into that folder.
    env.key(KeyCode::Char('a'));
    env.type_text("web1");
    env.key(KeyCode::Tab);
    env.type_text("192.0.2.1");
    env.key(KeyCode::Enter);
    assert_eq!(env.folder_names(), ["alpha", "beta", "  web1"]);

    // Nest a new folder by picking its parent in the form.
    env.key(KeyCode::Char('n'));
    env.type_text("nested");
    env.key(KeyCode::Tab);
    assert!(env.screen().contains("beta"), "defaults to the folder of the selection");
    env.key(KeyCode::Right); // (top level)
    env.key(KeyCode::Right); // alpha
    env.key(KeyCode::Enter);
    assert_eq!(env.folder_names(), ["alpha", "  nested", "beta", "  web1"]);

    // Edit the connection and move it to the top level.
    env.key(KeyCode::Down);
    env.key(KeyCode::Down);
    env.key(KeyCode::Char('e'));
    assert!(env.screen().contains("Edit connection"));
    env.key(KeyCode::BackTab); // last field: Folder
    env.key(KeyCode::Right);
    env.key(KeyCode::Enter);
    assert_eq!(env.folder_names(), ["alpha", "  nested", "beta", "web1"]);

    // Move "alpha" (with its contents) into "beta"; it cannot go into itself.
    env.key(KeyCode::Home);
    env.key(KeyCode::Char('e'));
    env.key(KeyCode::Tab);
    let screen = env.screen();
    assert!(screen.contains("Edit folder") && !screen.contains("alpha / nested"));
    env.key(KeyCode::Right);
    env.key(KeyCode::Enter);
    assert_eq!(env.folder_names(), ["beta", "  alpha", "    nested", "web1"]);

    // Fold / unfold everything.
    env.key(KeyCode::Char('<'));
    assert_eq!(env.folder_names(), ["beta", "web1"]);
    env.key(KeyCode::Char('>'));
    assert_eq!(env.folder_names().len(), 4);
    let saved = std::fs::read_to_string(env.dir.join("config.json")).unwrap();
    assert!(saved.contains("nested") && saved.contains("192.0.2.1"));
}

#[test]
fn sidebar_collapses_and_right_click_opens_a_menu() {
    let mut env = setup("sidebar", false);
    env.app.config.settings.shell =
        if cfg!(windows) { "cmd /c echo hi".into() } else { "sh -c 'echo hi'".into() };
    env.app.config.nodes = vec![crate::config::Node::Host(env.host(Backend::Native))];
    env.app.open_local(Place::NewTab);
    // Let the short-lived shell finish: a Windows pseudo console that never
    // gets its startup query answered takes minutes to close.
    env.pump("pty exit", |e| e.screen().contains("closed"));
    assert!(env.screen().contains("Connections"));
    let wide = env.app.geom.workspace.width;

    // The button in the sidebar's top border collapses it to a strip ...
    let button = env.app.geom.sidebar_toggle;
    env.click(MouseButton::Left, button.x + 1, button.y);
    assert!(!env.screen().contains("Connections"));
    assert!(env.app.geom.workspace.width > wide);
    // ... and a click on the strip brings it back.
    env.click(MouseButton::Left, 0, 6);
    assert!(env.screen().contains("Connections"));
    // The prefix command does the same.
    env.ctrl('b');
    env.key(KeyCode::Char('b'));
    assert!(!env.app.sidebar.visible);
    env.ctrl('b');
    env.key(KeyCode::Char('b'));
    let _ = env.screen();

    // Right-click on a connection: context menu; pick an entry with the mouse.
    let list = env.app.geom.sidebar_list;
    env.click(MouseButton::Right, list.x + 3, list.y);
    let screen = env.screen();
    assert!(screen.contains("Open 2x2 grid") && screen.contains("Edit / move"), "{screen}");
    let Some(Modal::Menu(menu)) = env.app.modals.last() else { panic!("expected a menu") };
    let edit = menu.items.iter().position(|(label, _)| label == "Edit / move").unwrap();
    let rect = env.app.geom.menu_items[edit].0;
    env.click(MouseButton::Left, rect.x + 2, rect.y);
    assert!(env.screen().contains("Edit connection"));
    env.key(KeyCode::Esc);

    // Right-click on empty space: menu driven from the keyboard.
    env.click(MouseButton::Right, list.x + 3, list.y + 5);
    assert!(env.screen().contains("Import ..."));
    env.key(KeyCode::Down);
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("New folder"));
    env.key(KeyCode::Esc);
    // A click outside a menu just closes it.
    env.click(MouseButton::Right, list.x + 3, list.y + 5);
    env.click(MouseButton::Left, 80, 20);
    assert!(env.app.modals.is_empty());
}

#[test]
fn grid_of_sessions_and_layout_preset() {
    let mut env = setup("grid", true);
    env.app.config.file = Some(env.dir.join("config.json"));
    env.store_password();
    env.app.config.nodes = vec![crate::config::Node::Host(env.host(Backend::Native))];

    // "g" on a connection: four sessions to it, tiled 2x2, in one tab.
    env.key(KeyCode::Char('g'));
    for _ in 0..4 {
        env.accept_host_key_once();
    }
    env.pump("four shells", |e| e.screen().matches("welcome-native").count() == 4);
    assert_eq!((env.app.tabs.len(), env.app.tabs[0].root.panes().len()), (1, 4));
    let mut corners: Vec<(u16, u16)> = env.app.geom.panes.iter().map(|(_, r, _)| (r.x, r.y)).collect();
    corners.sort();
    corners.dedup();
    assert_eq!(corners.len(), 4);
    assert_eq!(corners.iter().filter(|c| c.0 == corners[0].0).count(), 2, "two columns");

    // Save the tab as a preset, close it, and reopen everything at once.
    env.ctrl('b');
    env.key(KeyCode::Char('W'));
    assert!(env.screen().contains("Save layout as preset"));
    env.type_text("quad");
    env.key(KeyCode::Enter);
    assert!(std::fs::read_to_string(env.dir.join("config.json")).unwrap().contains("\"preset\""));
    env.ctrl('b');
    env.key(KeyCode::Char('X'));
    env.key(KeyCode::Char('y'));
    assert!(env.app.tabs.is_empty());
    assert!(env.screen().contains("quad"), "the preset is listed in the sidebar");

    env.key(KeyCode::Enter); // the preset row is selected
    for _ in 0..4 {
        env.accept_host_key_once();
    }
    env.pump("preset reconnects all four", |e| e.screen().matches("welcome-native").count() == 4);

    // The same through `--open quad` / the "Open at startup" setting.
    env.app.startup(Some("quad"));
    assert_eq!(env.app.tabs.len(), 2);
    assert_eq!(env.app.tabs[1].root.panes().len(), 4);
    for _ in 0..4 {
        env.accept_host_key_once();
    }
}

/// User A exports connections including passwords; user B imports them into
/// a vault without a master password, which then opens by itself.
#[test]
fn export_and_import_with_passwords() {
    use crate::config::{Folder, Node};
    let mut a = setup("export", false);
    a.store_password();
    let mut plain = a.host(Backend::System);
    plain.id = "host-2".into();
    plain.name = "nopass".into();
    plain.has_secret = false;
    let prod = Folder { name: "prod".into(), expanded: true, children: vec![Node::Host(a.host(Backend::Native))] };
    a.app.config.nodes = vec![Node::Folder(prod), Node::Host(plain)];
    a.app.vault.lock();
    let file = a.dir.join("share.json");
    let file_text = file.to_string_lossy().into_owned();

    a.key(KeyCode::Char('x'));
    assert!(a.screen().contains("Export connections"));
    a.ctrl('u');
    a.type_text(&file_text);
    a.key(KeyCode::Tab);
    a.key(KeyCode::Tab);
    a.key(KeyCode::Right); // Passwords: include
    a.key(KeyCode::Tab);
    a.type_text("share-pw");
    a.key(KeyCode::Enter);
    assert!(a.screen().contains("Passwords do not match"));
    a.key(KeyCode::Tab);
    a.type_text("share-pw");
    a.key(KeyCode::Enter);
    // The vault is locked: exporting passwords needs the master password.
    assert!(a.screen().contains("Unlock password vault"));
    a.type_text("master-pw");
    a.key(KeyCode::Enter);
    assert!(a.app.modals.is_empty(), "{}", a.screen());
    let raw = std::fs::read_to_string(&file).unwrap();
    assert!(raw.contains("testbox") && raw.contains("nopass") && raw.contains("alis_export"));
    assert!(!raw.contains(PASSWORD) && !raw.contains("master-pw") && !raw.contains("share-pw"));

    let mut b = setup("import", false);
    b.app.config.file = Some(b.dir.join("config.json"));
    b.key(KeyCode::Char('i'));
    assert!(b.screen().contains("Import connections"));
    b.key(KeyCode::Tab);
    b.type_text(&file_text);
    b.key(KeyCode::Tab);
    b.type_text("not-it");
    b.key(KeyCode::Enter);
    assert!(b.screen().contains("wrong password"), "{}", b.screen());
    b.ctrl('u');
    b.type_text("share-pw");
    b.key(KeyCode::Enter);
    // No vault yet. Leaving the master password empty means "never ask".
    assert!(b.screen().contains("Create password vault"));
    b.key(KeyCode::Enter);
    assert!(b.app.modals.is_empty(), "{}", b.screen());
    assert!(b.app.vault.is_keyfile());
    assert!(b.screen().contains("vault: auto"));
    assert_eq!(b.folder_names(), ["imported: share", "  prod", "    testbox", "  nopass"]);

    let path = b.app.config.find_path(&|n| matches!(n, Node::Host(h) if h.name == "testbox")).unwrap();
    let Some(Node::Host(imported)) = b.app.config.node(&path).cloned() else { panic!() };
    assert_ne!(imported.id, "host-1", "imported hosts get fresh ids");
    assert!(imported.has_secret);
    assert_eq!(b.app.vault.get(&imported.id).unwrap().password, PASSWORD);
    let saved = std::fs::read_to_string(b.dir.join("config.json")).unwrap();
    assert!(saved.contains("testbox") && !saved.contains(PASSWORD));

    // Next start: no master password prompt, the secrets are simply there.
    let mut again = Vault::new(b.dir.join("vault.json"));
    assert!(again.auto_unlock().unwrap());
    assert_eq!(again.get(&imported.id).unwrap().password, PASSWORD);

    // Importing without the file password brings the connections only.
    b.key(KeyCode::Char('i'));
    b.key(KeyCode::Tab);
    b.type_text(&file_text);
    b.key(KeyCode::Enter);
    assert!(b.app.modals.is_empty(), "{}", b.screen());
    let hosts = b.app.config.hosts_under(&[1]);
    assert_eq!(hosts.len(), 2);
    assert!(hosts.iter().all(|h| !h.has_secret));

    // A master password can be added later (prefix K) ...
    b.ctrl('b');
    b.key(KeyCode::Char('K'));
    assert!(b.screen().contains("Vault master password"));
    b.type_text("new-master");
    b.key(KeyCode::Tab);
    b.type_text("new-master");
    b.key(KeyCode::Enter);
    assert!(!b.app.vault.is_keyfile() && !b.dir.join("vault.key").exists());
    // ... after which a fresh start has to ask again.
    let mut locked = Vault::new(b.dir.join("vault.json"));
    assert!(!locked.auto_unlock().unwrap());
    locked.unlock("new-master").unwrap();
    assert_eq!(locked.get(&imported.id).unwrap().password, PASSWORD);
}

/// `prefix f` opens the file browser in the directory the shell is in, and
/// `g` goes to any directory typed in.
#[test]
fn sftp_follows_the_shell_directory_and_goes_to_typed_paths() {
    let mut env = setup("goto", true);
    env.connect();
    let shell = env.app.focused_pane().unwrap();
    // (path shown, has this entry) of a connected file browser's remote side.
    fn at(e: &Env, pane: crate::layout::PaneId, path: &str, entry: &str) -> bool {
        match e.app.panes.get(&pane) {
            Some(PaneKind::Files(b)) => {
                b.status == Status::Connected
                    && b.remote.path == path
                    && b.remote.entries.iter().any(|x| x.name == entry)
            }
            _ => false,
        }
    }
    fn message(e: &Env, pane: crate::layout::PaneId) -> (String, bool) {
        match e.app.panes.get(&pane) {
            Some(PaneKind::Files(b)) => (b.message.clone(), b.is_error),
            _ => Default::default(),
        }
    }

    // The shell tells where it is through its window title ...
    env.app.handle(AppEvent::Output(shell, b"\x1b]0;tester@testbox: ~/sub\x07".to_vec()));
    env.ctrl('b');
    env.key(KeyCode::Char('f'));
    env.accept_host_key_once();
    let files = env.app.focused_pane().unwrap();
    assert_ne!(files, shell);
    env.pump("browser opens in ~/sub", |e| at(e, files, "/sub", "nested.txt"));
    assert_eq!(env.app.tabs[0].root.panes().len(), 2);

    // Go to: the form starts with the current path.
    env.key(KeyCode::Char('g'));
    assert!(env.screen().contains("Go to directory"));
    env.key(KeyCode::Enter);
    env.pump("same directory", |e| at(e, files, "/sub", "nested.txt"));
    let go = |env: &mut Env, path: &str| {
        env.key(KeyCode::Char('g'));
        env.ctrl('u');
        env.type_text(path);
        env.key(KeyCode::Enter);
    };
    go(&mut env, "/");
    env.pump("absolute path", |e| at(e, files, "/", "remote.txt"));
    go(&mut env, "sub");
    env.pump("relative path", |e| at(e, files, "/sub", "nested.txt"));
    go(&mut env, "~");
    env.pump("home", |e| at(e, files, "/", "remote.txt"));
    go(&mut env, "~/sub");
    env.pump("below home", |e| at(e, files, "/sub", "nested.txt"));
    // A directory that is not there: an error, and the panel stays.
    go(&mut env, "/no/such/dir");
    env.pump("error shown", |e| message(e, files).1);
    env.pump("still in /sub", |e| at(e, files, "/sub", "nested.txt"));
    assert!(message(&env, files).1, "the error stays visible");
    go(&mut env, "..");
    env.pump("parent", |e| at(e, files, "/", "sub"));
    assert!(!message(&env, files).1, "a successful go-to clears the error");

    // Clicking the path in the panel's title opens the same form; and the
    // local side works the same way.
    let title = env.app.geom.file_titles.iter().find(|t| t.0 == files && t.1 == Which::Local).unwrap().2;
    env.click(MouseButton::Left, title.x + 4, title.y);
    assert!(env.screen().contains("Go to directory"));
    env.ctrl('u');
    let local = env.dir.join("local");
    std::fs::write(local.join("here.txt"), b"x").unwrap();
    env.type_text(&local.to_string_lossy());
    env.key(KeyCode::Enter);
    {
        let Some(PaneKind::Files(b)) = env.app.panes.get(&files) else { panic!() };
        assert_eq!(b.active, Which::Local);
        assert!(b.local.entries.iter().any(|x| x.name == "here.txt"), "{:?}", b.local.path);
        assert!(!b.is_error);
    }
    go(&mut env, "does-not-exist");
    assert!(message(&env, files).1);
    {
        let Some(PaneKind::Files(b)) = env.app.panes.get(&files) else { panic!() };
        assert!(b.local.entries.iter().any(|x| x.name == "here.txt"), "the local panel stays");
    }

    // ... or, better, with OSC 7. From the file browser `prefix f` opens a
    // second browser in the directory the first one shows.
    env.app.handle(AppEvent::Output(shell, b"\x1b]7;file://testbox/sub\x1b\\".to_vec()));
    env.app.handle(AppEvent::Output(shell, b"\x1b]0;tester@testbox: ~\x07".to_vec()));
    let (_, _, inner) = *env.app.geom.panes.iter().find(|p| p.0 == shell).unwrap();
    env.click(MouseButton::Left, inner.x + 1, inner.y + 1);
    assert_eq!(env.app.focused_pane(), Some(shell));
    env.ctrl('b');
    env.key(KeyCode::Char('f'));
    env.accept_host_key_once();
    let second = env.app.focused_pane().unwrap();
    env.pump("OSC 7 wins over the title", |e| at(e, second, "/sub", "nested.txt"));

    // A directory the SFTP server does not have: the home directory, with a note.
    env.app.handle(AppEvent::Output(shell, b"\x1b]7;file://testbox/gone/away\x1b\\".to_vec()));
    env.click(MouseButton::Left, inner.x + 1, inner.y + 1);
    env.ctrl('b');
    env.key(KeyCode::Char('f'));
    env.accept_host_key_once();
    let third = env.app.focused_pane().unwrap();
    env.pump("falls back to home", |e| at(e, third, "/", "remote.txt"));
    let (text, is_error) = message(&env, third);
    assert!(is_error && text.contains("/gone/away"), "{text}");
}

/// With the built-in clipboard off, copied text is only handed to the
/// hosting terminal (OSC 52) - also what a program inside a pane copies.
#[test]
fn clipboard_toggle_and_osc52_from_panes() {
    let mut env = setup("clip", true);
    env.app.config.file = Some(env.dir.join("config.json"));
    env.connect();
    let pane = env.app.focused_pane().unwrap();
    assert!(env.screen().contains("clip: terminal"), "tests run with the built-in clipboard off");

    // Drag over the banner: Alis selects, the terminal is asked to copy.
    let (_, _, inner) = *env.app.geom.panes.iter().find(|p| p.0 == pane).unwrap();
    let row = inner.y + 1; // below the "Connecting to ..." line
    let mouse = |env: &mut Env, kind, x| {
        env.app.on_mouse(MouseEvent { kind, column: x, row, modifiers: KeyModifiers::NONE })
    };
    mouse(&mut env, MouseEventKind::Down(MouseButton::Left), inner.x);
    mouse(&mut env, MouseEventKind::Drag(MouseButton::Left), inner.x + 6);
    mouse(&mut env, MouseEventKind::Up(MouseButton::Left), inner.x + 6);
    assert_eq!(env.app.clipboard.take().as_deref(), Some("welcome"), "sent to the terminal as OSC 52");
    assert!(env.screen().contains("handed to your terminal"));
    // Right-click still pastes what was selected here.
    env.click(MouseButton::Right, inner.x + 1, inner.y + 3);
    env.pump("pasted the selection", |e| e.screen().matches("welcome").count() == 2);

    // A program in the pane (tmux, vim ...) copies with OSC 52: passed on.
    env.app.handle(AppEvent::Output(pane, b"\x1b]52;c;ZnJvbSB0bXV4\x07".to_vec()));
    assert_eq!(env.app.clipboard.take().as_deref(), Some("from tmux"));

    // prefix y switches, and the choice is remembered.
    env.ctrl('b');
    env.key(KeyCode::Char('y'));
    assert!(env.app.system_clipboard);
    assert!(env.screen().contains("clip: built-in"));
    assert!(std::fs::read_to_string(env.dir.join("config.json")).unwrap().contains("\"clipboard\": true"));
    env.ctrl('b');
    env.key(KeyCode::Char('y'));
    assert!(!env.app.system_clipboard);
    assert!(env.screen().contains("clip: terminal"));
    assert!(std::fs::read_to_string(env.dir.join("config.json")).unwrap().contains("\"clipboard\": false"));
    let config: Config = serde_json::from_str(&std::fs::read_to_string(env.dir.join("config.json")).unwrap()).unwrap();
    assert!(!config.settings.clipboard);
    // An older config file without the setting keeps the built-in clipboard.
    let old: Config = serde_json::from_str("{\"settings\": {\"mouse\": true}}").unwrap();
    assert!(old.settings.clipboard);
}

/// Connections and passwords come over from an mRemoteNG file.
#[test]
fn import_from_mremoteng() {
    use crate::config::Node;
    let mut env = setup("mrng", false);
    env.app.config.file = Some(env.dir.join("config.json"));
    let (plain, full) = crate::mremoteng::tests::sample("their master", 1000);
    let file = env.dir.join("confCons.xml");
    std::fs::write(&file, plain).unwrap();

    env.key(KeyCode::Char('i'));
    env.key(KeyCode::Right);
    env.key(KeyCode::Right);
    assert!(env.screen().contains("mRemoteNG (confCons.xml)"), "{}", env.screen());
    env.key(KeyCode::Tab);
    env.type_text(&file.to_string_lossy());
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("protected with a master password"), "{}", env.screen());
    env.key(KeyCode::Tab);
    env.type_text("not theirs");
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("wrong mRemoteNG master password"), "{}", env.screen());
    env.ctrl('u');
    env.type_text("their master");
    env.key(KeyCode::Enter);
    // There are passwords to keep and no vault yet (empty: no master password).
    assert!(env.screen().contains("Create password vault"), "{}", env.screen());
    env.key(KeyCode::Enter);
    assert!(env.app.modals.is_empty(), "{}", env.screen());

    // The RDP / VNC entries and the folder that held only those are left out;
    // "Lab" was collapsed in mRemoteNG and stays so.
    assert_eq!(
        env.folder_names(),
        ["imported: mRemoteNG", "  Production", "    web1", "    web2", "    Lab", "  jump & \"bastion\""]
    );
    let status = env.app.status.as_ref().unwrap().0.clone();
    assert_eq!(status, "Imported 4 connection(s) and 2 password(s); skipped 3 that are not SSH (RDP 2, VNC 1)");
    let host = |e: &Env, name: &str| {
        let path = e.app.config.find_path(&|n| matches!(n, Node::Host(h) if h.name == name)).unwrap();
        let Some(Node::Host(h)) = e.app.config.node(&path).cloned() else { panic!() };
        h
    };
    let web1 = host(&env, "web1");
    assert_eq!((web1.user.as_str(), web1.host.as_str(), web1.port, web1.has_secret), ("root", "10.0.0.1", 22, true));
    assert_eq!(env.app.vault.get(&web1.id).unwrap().password, "web1-secret \u{131}");
    let web2 = host(&env, "web2");
    assert_eq!((web2.user.as_str(), web2.port), ("deploy", 2222), "inherited from the container");
    assert_eq!(env.app.vault.get(&web2.id).unwrap().password, "folder-secret");
    assert!(!host(&env, "old-router").has_secret);
    let saved = std::fs::read_to_string(env.dir.join("config.json")).unwrap();
    assert!(saved.contains("10.0.0.1") && !saved.contains("web1-secret") && !saved.contains("folder-secret"));

    // A fully encrypted file, recognised although the source was left at
    // "Alis export file".
    std::fs::write(&file, full).unwrap();
    env.key(KeyCode::Char('i'));
    env.key(KeyCode::Tab);
    env.type_text(&file.to_string_lossy());
    env.key(KeyCode::Tab);
    env.type_text("their master");
    env.key(KeyCode::Enter);
    assert!(env.app.modals.is_empty(), "{}", env.screen());
    assert_eq!(env.folder_names().iter().filter(|n| *n == "imported: mRemoteNG").count(), 2);
    assert_eq!(env.app.config.hosts_under(&[0]).len() + env.app.config.hosts_under(&[1]).len(), 8);

    // No file given and no mRemoteNG installation to find: say what is needed.
    if crate::mremoteng::default_file().is_none() {
        env.key(KeyCode::Char('i'));
        env.key(KeyCode::Right);
        env.key(KeyCode::Right);
        env.key(KeyCode::Enter);
        assert!(env.screen().contains("confCons.xml"), "{}", env.screen());
    }
}

/// A vault with a master password asks for it when Alis starts, not in
/// the middle of the first connection.
#[test]
fn master_password_is_asked_at_startup() {
    use crate::config::Node;
    let mut env = setup("startup", true);
    // No vault at all: nothing to ask.
    env.app.startup(None);
    assert!(env.app.modals.is_empty());

    env.store_password();
    env.app.config.nodes = vec![Node::Host(env.host(Backend::Native))];
    env.app.vault.lock();
    env.app.startup(None);
    assert!(env.screen().contains("Unlock password vault"), "{}", env.screen());
    env.type_text("wrong");
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("wrong master password"));
    env.type_text("master-pw");
    env.key(KeyCode::Enter);
    assert!(env.app.modals.is_empty() && env.app.vault.is_unlocked() && env.app.tabs.is_empty());
    assert!(env.screen().contains("vault: open"));
    // Connecting afterwards goes straight to the host (its key, then the shell).
    env.key(KeyCode::Enter);
    env.accept_host_key_once();
    env.pump("shell banner", |e| e.screen().contains("welcome-native"));
    assert!(env.app.modals.is_empty());
    env.ctrl('b');
    env.key(KeyCode::Char('X'));
    env.key(KeyCode::Char('y'));
    assert!(env.app.tabs.is_empty());

    // Something to open at startup waits for the answer.
    env.app.vault.lock();
    env.app.startup(Some("testbox"));
    assert!(env.screen().contains("Unlock password vault"));
    assert!(env.app.tabs.is_empty(), "nothing connects before the vault question is answered");
    env.type_text("master-pw");
    env.key(KeyCode::Enter);
    assert_eq!(env.app.tabs.len(), 1);
    env.accept_host_key_once();
    env.pump("shell banner", |e| e.screen().contains("welcome-native"));
    env.ctrl('b');
    env.key(KeyCode::Char('X'));
    env.key(KeyCode::Char('y'));

    // Esc: carry on without the stored passwords.
    env.app.vault.lock();
    env.app.startup(None);
    env.key(KeyCode::Esc);
    assert!(env.app.modals.is_empty() && !env.app.vault.is_unlocked());

    // A vault without a master password opens by itself, as before.
    env.app.vault.unlock("master-pw").unwrap();
    env.app.vault.rekey("").unwrap();
    env.app.vault.lock();
    env.app.startup(None);
    assert!(env.app.modals.is_empty() && env.app.vault.is_unlocked());
}

/// While the prefix is armed the status bar lists what can follow, with the
/// keys in colour.
#[test]
fn shortcut_keys_are_highlighted_in_the_hints() {
    let mut env = setup("hints", false);
    fn bar(env: &mut Env, width: u16) -> (String, String) {
        env.status_bar(width)
    }

    // The sidebar has the focus: its keys, the prefix and the mouse.
    assert!(env.app.focus == crate::app::Focus::Sidebar);
    let (text, lit) = bar(&mut env, 260);
    assert!(text.starts_with(" Enter connect  v/s split  g grid  f sftp  o programs  p password  a add"), "{text}");
    assert!(text.trim_end().ends_with("? help  q quit  Ctrl+B prefix  right-click menu"), "{text}");
    assert_eq!(lit, "Enterv/sgfopaned/ixb?qCtrl+Bright-click");
    env.key(KeyCode::Char('/'));
    let (text, lit) = bar(&mut env, 110);
    assert_eq!(text.trim(), "type to search  Enter open  Tab keep  Esc clear");
    assert_eq!(lit, "EnterTabEsc");
    env.key(KeyCode::Esc);

    env.ctrl('b');
    let (text, lit) = bar(&mut env, 110);
    assert!(text.starts_with(" | split right  - split down  arrows focus  Ctrl+arrows resize  x close"), "{text}");
    assert_eq!(lit, "|-arrowsCtrl+arrowsxzS", "only the keys are in colour");
    // Too narrow for all of them: cut between two hints, never inside one.
    assert!(text.trim_end().ends_with("z zoom  S sync input \u{2026}"), "{text}");
    let (text, lit) = bar(&mut env, 300);
    assert!(text.trim_end().ends_with(", settings  T themes  ? help  q quit"), "{text}");
    assert!(lit.ends_with("n/p/1-9fgeF3rmtb,T?q"), "{lit}");

    // A message does not hide them; it is there again once a key was chosen.
    env.app.notify("something happened".to_string());
    assert!(bar(&mut env, 110).0.contains("split right"));
    env.key(KeyCode::Esc);
    let (text, _) = bar(&mut env, 110);
    assert!(!env.app.prefix_armed && text.contains("something happened"), "{text}");

    // The help marks its keys the same way.
    env.key(KeyCode::Char('?'));
    let buf = env.buffer(110);
    let rows: Vec<(String, String)> = (0..buf.area.height).map(|y| lit_row(&buf, y)).collect();
    let lit = |needle: &str| {
        let row = rows.iter().find(|(text, _)| text.contains(needle));
        row.unwrap_or_else(|| panic!("no help line with {needle:?}")).1.clone()
    };
    assert_eq!(lit("PREFIX KEY:"), "Ctrl+B");
    assert_eq!(lit("split right (new session"), "|%v");
    assert_eq!(lit("move focus"), "arrowsh j k lo");
    assert_eq!(lit("page up"), "PgUp[Shift+PgUp/PgDn");
    assert_eq!(lit("send Ctrl+B to the pane"), "qCtrl+B Ctrl+B");
    // Columns are where they were: the marks take no room.
    let column = |needle: &str| rows.iter().find_map(|(text, _)| text.find(needle)).unwrap();
    assert_eq!(column("| "), column("- "));
    assert_eq!(column("split right"), column("split down"));
}

/// Programs that draw frames with the terminal's line-drawing character set
/// (curses: sngrep, dialog ...) get lines, not the letters that stand for them.
#[test]
fn line_drawing_character_set() {
    let mut env = setup("lines", false);
    env.app.config.settings.shell =
        if cfg!(windows) { "cmd /c echo ready".into() } else { "sh -c 'echo ready'".into() };
    env.app.open_local(Place::NewTab);
    env.pump("pty output", |e| e.screen().contains("ready"));
    let pane = env.app.focused_pane().unwrap();
    // As sngrep sends it, in pieces: a frame with a title, colours in between.
    for part in ["\r\n\x1b(0lqq", "wqqk\x1b(B\r\n\x1b", "(0x\x1b(B q\x1b[32m\x1b(", "0x\x1b[0m\x1b(B x\x1b(0x\r\nmqqvqqj\x1b(B\r\nxq\r\n"] {
        env.app.handle(AppEvent::Output(pane, part.as_bytes().to_vec()));
    }
    let screen = env.screen();
    for line in ["\u{250c}\u{2500}\u{2500}\u{252c}\u{2500}\u{2500}\u{2510}", "\u{2502} q\u{2502} x\u{2502}", "\u{2514}\u{2500}\u{2500}\u{2534}\u{2500}\u{2500}\u{2518}", "xq"] {
        assert!(screen.lines().any(|l| l.contains(line)), "missing {line:?} in:\n{screen}");
    }
    // Windows: let the pane's process end before the pane goes away.
    env.pump("pty exit", |e| e.screen().contains("closed"));
}

/// The session of a terminal pane.
fn term(env: &mut Env, pane: crate::layout::PaneId) -> &mut crate::session::Session {
    match env.app.panes.get_mut(&pane) {
        Some(PaneKind::Term(s)) => s,
        _ => panic!("not a terminal pane"),
    }
}

/// Have all programs in the panes ended?
fn all_ended(env: &Env) -> bool {
    env.app.panes.values().all(|pane| matches!(pane, PaneKind::Term(s) if !s.is_alive()))
}

/// A command line that prints `text` and ends.
fn say(text: &str) -> String {
    if cfg!(windows) { format!("cmd /c echo {text}") } else { format!("sh -c 'echo {text}'") }
}

#[test]
fn colour_themes_are_listed_previewed_and_chosen() {
    use ratatui::style::Color;
    let mut env = setup("themes", false);
    env.app.config.file = Some(env.dir.join("config.json"));
    let default = env.app.theme;
    assert_eq!(default, crate::theme::Theme::resolve("default", &[], &Default::default()).0);
    // (The program's name in the tab bar is in the accent colour.)
    let accent = |env: &mut Env| env.buffer(110)[(1, 0)].fg;
    let theme_keys = |env: &mut Env, downs: usize| {
        env.ctrl('b');
        env.key(KeyCode::Char('T'));
        for _ in 0..downs {
            env.key(KeyCode::Down);
        }
    };

    // Prefix T: the list of themes, the one in use selected.
    theme_keys(&mut env, 0);
    let screen = env.screen();
    for text in ["Colour theme", "solarized dark", "blackboard", "New theme ...", "e edit  n copy  d remove"] {
        assert!(screen.contains(text), "missing {text:?} in\n{screen}");
    }
    assert_eq!(accent(&mut env), default.accent);
    // Moving through it shows each theme at once, without choosing it.
    env.key(KeyCode::Down);
    assert_eq!(accent(&mut env), Color::Indexed(25), "light");
    env.key(KeyCode::Down);
    let buf = env.buffer(110);
    let workspace = env.app.geom.workspace;
    let solarized = Color::Rgb(0x00, 0x2b, 0x36);
    assert_eq!(buf[(workspace.right() - 1, workspace.bottom() - 1)].bg, solarized, "the whole screen is painted");
    assert_eq!((env.app.theme, env.app.config.settings.theme.as_str()), (default, "default"));
    // Esc leaves everything as it was.
    env.key(KeyCode::Esc);
    assert!(env.app.modals.is_empty());
    assert_eq!(accent(&mut env), default.accent);

    // Enter chooses, for now and for the next start.
    theme_keys(&mut env, 2);
    env.key(KeyCode::Enter);
    assert_eq!(env.app.config.settings.theme, "solarized dark");
    assert_eq!(env.app.theme.bg, solarized);
    assert!(env.status_bar(110).0.contains("Colour theme: solarized dark"));
    let saved = std::fs::read_to_string(env.dir.join("config.json")).unwrap();
    assert!(saved.contains("\"theme\": \"solarized dark\""), "{saved}");
    // The list opens where the theme in use is; blackboard is five further down.
    theme_keys(&mut env, 5);
    env.key(KeyCode::Enter);
    assert_eq!(env.app.config.settings.theme, "blackboard");
    assert_eq!(env.app.theme.bg, Color::Rgb(0x0c, 0x10, 0x21));

    // The settings have the theme as their last field.
    env.ctrl('b');
    env.key(KeyCode::Char(','));
    assert!(env.screen().contains("Colour theme"));
    for _ in 0..10 {
        env.key(KeyCode::Tab);
    }
    env.key(KeyCode::Left);
    env.key(KeyCode::Enter);
    assert!(env.app.modals.is_empty(), "{}", env.screen());
    assert_eq!(env.app.config.settings.theme, "dracula");

    // Single colours can be replaced in config.json; what cannot be used is named.
    let colors = &mut env.app.config.settings.colors;
    colors.insert("accent".into(), "#ff0000".into());
    colors.insert("key".into(), "no-colour".into());
    colors.insert("nosuch".into(), "red".into());
    theme_keys(&mut env, 0);
    env.key(KeyCode::Enter);
    assert_eq!(env.app.theme.accent, Color::Rgb(255, 0, 0));
    let (text, _) = env.status_bar(110);
    assert!(text.contains("cannot use these colours") && text.contains("key") && text.contains("nosuch"), "{text}");
}

#[test]
fn theme_editor_makes_changes_and_removes_themes() {
    use crate::app::EditorInput;
    use ratatui::style::Color;
    let mut env = setup("editor", false);
    env.app.config.file = Some(env.dir.join("config.json"));
    let default = env.app.theme;
    fn editor(env: &mut Env) -> &mut crate::app::ThemeEditor {
        match env.app.modals.last_mut() {
            Some(Modal::Theme(editor)) => editor,
            _ => panic!("the theme editor is not open"),
        }
    }
    let retype = |env: &mut Env, key: char, text: &str| {
        env.key(KeyCode::Char(key));
        env.ctrl('u');
        env.type_text(text);
        env.key(KeyCode::Enter);
    };
    let colour = |env: &mut Env, text: &str| {
        env.key(KeyCode::Enter);
        env.type_text(text);
        env.key(KeyCode::Enter);
    };
    // The list of themes, `ups` entries above the one in use (it goes round).
    let list = |env: &mut Env, ups: usize| {
        env.ctrl('b');
        env.key(KeyCode::Char('T'));
        for _ in 0..ups {
            env.key(KeyCode::Up);
        }
    };

    // "New theme ..." (the last entry) starts from the theme in use.
    list(&mut env, 1);
    env.key(KeyCode::Enter);
    let screen = env.screen();
    for text in ["New theme", "Name  default copy", "a copy of default", "focused borders, active tab", "type a colour"] {
        assert!(screen.contains(text), "missing {text:?} in\n{screen}");
    }
    // Enter on a part: type its colour. The whole screen shows it at once.
    env.key(KeyCode::Down);
    env.key(KeyCode::Down);
    colour(&mut env, "#ff8800");
    assert_eq!(editor(&mut env).theme.accent, Color::Rgb(255, 136, 0));
    assert_eq!(env.buffer(110)[(1, 0)].fg, Color::Rgb(255, 136, 0), "the tab bar behind the editor");
    assert_eq!(env.app.theme, default, "nothing is kept before it is saved");
    assert!(env.screen().contains("#ff8800") && env.screen().contains("changed"));
    // What is no colour is not taken.
    colour(&mut env, "chalk");
    assert!(env.screen().contains("'chalk' is no colour"));
    assert!(editor(&mut env).input.is_some());
    env.key(KeyCode::Esc);
    assert!(editor(&mut env).input.is_none() && editor(&mut env).theme.accent == Color::Rgb(255, 136, 0));
    // r g b: a little more of each; R G B: less.
    for key in ['b', 'R', 'g'] {
        env.key(KeyCode::Char(key));
    }
    assert_eq!(editor(&mut env).theme.accent, Color::Rgb(247, 144, 8));
    // c / v carry a colour to another part; t is the terminal's own, d what it was.
    env.key(KeyCode::Char('c'));
    env.key(KeyCode::Down);
    env.key(KeyCode::Char('v'));
    assert_eq!(editor(&mut env).theme.on_accent, Color::Rgb(247, 144, 8));
    env.key(KeyCode::Char('t'));
    assert_eq!(editor(&mut env).theme.on_accent, Color::Reset);
    assert!(env.screen().contains("terminal's own"));
    env.key(KeyCode::Char('d'));
    assert_eq!(editor(&mut env).theme.on_accent, default.on_accent);
    // A palette colour is turned into red, green and blue to be changed.
    env.key(KeyCode::Char('r'));
    assert_eq!(editor(&mut env).theme.on_accent, Color::Rgb(8, 0, 0));
    env.key(KeyCode::Char('d'));

    // The sixteen colours of the panes are the terminal's until one is set.
    env.key(KeyCode::End);
    let screen = env.screen();
    assert!(screen.contains("in panes: bright white") && screen.contains("The panes use the terminal's"), "{screen}");
    assert_eq!(editor(&mut env).theme.ansi, None);
    colour(&mut env, "#fefefe");
    let ansi = editor(&mut env).theme.ansi.expect("a palette of its own");
    assert_eq!((ansi[15], ansi[1]), (Color::Rgb(254, 254, 254), Color::Indexed(1)));
    env.key(KeyCode::Char('a'));
    assert_eq!(editor(&mut env).theme.ansi, None, "a: all the terminal's again");
    env.key(KeyCode::Char('a'));
    assert_eq!(editor(&mut env).theme.ansi.unwrap()[15], Color::Indexed(15));

    // The name: not a built-in one.
    retype(&mut env, 'n', "Nord");
    env.key(KeyCode::Char('s'));
    assert!(env.screen().contains("'Nord' is a built-in theme"), "{}", env.screen());
    retype(&mut env, 'n', "Chalk");
    env.key(KeyCode::Char('s'));
    assert!(env.app.modals.is_empty(), "{}", env.screen());
    assert_eq!(env.app.config.themes.len(), 1);
    assert_eq!((env.app.config.settings.theme.as_str(), env.app.theme.accent), ("Chalk", Color::Rgb(247, 144, 8)));
    assert!(env.status_bar(110).0.contains("Theme 'Chalk' saved"));
    let saved = std::fs::read_to_string(env.dir.join("config.json")).unwrap();
    assert!(saved.contains("\"themes\"") && saved.contains("\"accent\": \"#f79008\""), "{saved}");
    // It is read back as it was saved.
    let back: Config = serde_json::from_str(&saved).unwrap();
    assert_eq!(crate::theme::Theme::resolve("chalk", &back.themes, &Default::default()), (env.app.theme, vec![]));

    // It is in the list, after the built-in ones. "e" changes it.
    list(&mut env, 0);
    assert!(env.screen().contains("Chalk  (yours)"));
    env.key(KeyCode::Char('e'));
    let screen = env.screen();
    assert!(screen.contains("Edit theme") && screen.contains("Name  Chalk"), "{screen}");
    env.key(KeyCode::Down);
    colour(&mut env, "17");
    // Esc with changes asks first.
    env.key(KeyCode::Esc);
    assert!(env.screen().contains("Theme not saved"));
    env.key(KeyCode::Char('n'));
    assert_eq!(editor(&mut env).theme.bg, Color::Indexed(17));
    env.key(KeyCode::Esc);
    env.key(KeyCode::Char('y'));
    assert!(env.app.modals.is_empty() && env.app.theme.bg == Color::Reset);
    // Saved, it replaces the theme it was.
    list(&mut env, 0);
    env.key(KeyCode::Char('e'));
    env.key(KeyCode::Down);
    colour(&mut env, "17");
    env.key(KeyCode::Char('s'));
    assert_eq!((env.app.config.themes.len(), env.app.theme.bg), (1, Color::Indexed(17)));

    // "n" makes a copy; two themes cannot have one name.
    list(&mut env, 0);
    env.key(KeyCode::Char('n'));
    assert!(env.screen().contains("Name  Chalk copy"));
    env.key(KeyCode::Char('s'));
    assert_eq!(env.app.config.themes.len(), 2);
    assert_eq!(env.app.config.settings.theme, "Chalk copy");
    list(&mut env, 0);
    env.key(KeyCode::Char('n'));
    assert!(env.screen().contains("Name  Chalk copy copy"));
    retype(&mut env, 'n', "chalk");
    env.key(KeyCode::Char('s'));
    assert!(env.screen().contains("There is a theme called 'chalk' already"));
    env.key(KeyCode::Esc);
    env.key(KeyCode::Char('y'));
    assert!(env.app.modals.is_empty() && env.app.config.themes.len() == 2);

    // A built-in theme is edited as a copy, and cannot be removed.
    let built_in = crate::theme::names().len();
    list(&mut env, built_in + 1);
    env.key(KeyCode::Char('e'));
    let screen = env.screen();
    assert!(screen.contains("New theme") && screen.contains("Name  default copy"), "{screen}");
    env.key(KeyCode::Esc);
    assert!(env.app.modals.is_empty(), "unchanged: closed without asking");
    list(&mut env, built_in + 1);
    env.key(KeyCode::Char('d'));
    assert!(env.status_bar(110).0.contains("'default' is built in"));
    // One of the user's can; the theme in use falls back to the default.
    list(&mut env, 0);
    env.key(KeyCode::Char('d'));
    assert!(env.screen().contains("Remove the theme 'Chalk copy'?"));
    env.key(KeyCode::Char('y'));
    assert_eq!(env.app.config.themes.len(), 1);
    assert_eq!((env.app.config.settings.theme.as_str(), env.app.theme), ("default", default));

    // The mouse: a click selects a part, a second one starts typing.
    list(&mut env, 2);
    env.key(KeyCode::Char('e'));
    assert!(env.screen().contains("Name  Chalk"));
    let row = env.app.geom.theme_rows.iter().find(|(_, part)| *part == 5).unwrap().0;
    env.click(MouseButton::Left, row.x + 3, row.y);
    assert!(editor(&mut env).sel == 5 && editor(&mut env).input.is_none());
    env.click(MouseButton::Left, row.x + 3, row.y);
    assert!(matches!(editor(&mut env).input, Some((EditorInput::Color, _))));
    env.type_text("#123456");
    env.key(KeyCode::Enter);
    assert_eq!(editor(&mut env).theme.bar_fg, Color::Rgb(0x12, 0x34, 0x56));
    // "colors" in config.json wins over any theme: said where it matters.
    env.app.config.settings.colors.insert("bar_fg".into(), "red".into());
    assert!(env.screen().contains("\"colors\" in config.json sets this one"));
}

#[test]
fn connection_list_search_names_only_and_quick_view() {
    use crate::config::{Folder, Node};
    let mut env = setup("list", false);
    env.app.config.file = Some(env.dir.join("config.json"));
    let base = Host { has_secret: false, port: 22, ..env.host(Backend::Native) };
    let host = |name: &str, addr: &str, user: &str, note: &str| {
        Node::Host(Host {
            id: name.into(),
            name: name.into(),
            host: addr.into(),
            user: user.into(),
            description: note.into(),
            ..base.clone()
        })
    };
    env.app.config.nodes = vec![
        Node::Folder(Folder {
            name: "prod".into(),
            expanded: true,
            children: vec![
                host("web1", "10.0.0.5", "deploy", "nginx front"),
                host("db1", "10.0.0.6", "postgres", "database"),
            ],
        }),
        // (Nothing listens on port 1: opening it fails at once.)
        Node::Host(Host { id: "lab".into(), name: "lab".into(), port: 1, ..base.clone() }),
    ];
    let all = ["prod", "  web1", "  db1", "lab"];
    assert_eq!(env.folder_names(), all);

    // The quick view under the list: what the selected row is.
    let screen = env.screen();
    assert!(screen.contains("/ search") && screen.contains("deploy@10.0.0.5"), "{screen}");
    assert!(screen.contains("Quick view") && screen.contains("2 connection(s)"), "{screen}");
    env.key(KeyCode::Down);
    let screen = env.screen();
    for line in ["Name  web1", "Host  10.0.0.5", "Port  22", "User  deploy", "Auth  password", "Note  nginx front"] {
        assert!(screen.contains(line), "missing {line:?} in\n{screen}");
    }
    let tall = env.app.geom.sidebar_list.height;
    env.key(KeyCode::Char('I'));
    assert!(!env.screen().contains("Host  10.0.0.5") && !env.app.config.settings.quick_view);
    assert!(env.app.geom.sidebar_list.height > tall, "the list gets the room");
    env.key(KeyCode::Char('I'));
    assert!(env.screen().contains("Host  10.0.0.5"));

    // Names only.
    env.key(KeyCode::Char('D'));
    let screen = env.screen();
    assert!(!screen.contains("deploy@10.0.0.5") && screen.contains("web1"), "{screen}");
    let saved = std::fs::read_to_string(env.dir.join("config.json")).unwrap();
    assert!(saved.contains("\"list_details\": false"), "{saved}");
    env.key(KeyCode::Char('D'));
    assert!(env.screen().contains("deploy@10.0.0.5"));

    // Search: any case, in the description too; the folders stay for context.
    env.key(KeyCode::Char('/'));
    env.type_text("FRONT");
    assert_eq!(env.folder_names(), ["prod", "  web1"]);
    let screen = env.screen();
    assert!(screen.contains("/FRONT") && screen.contains("1 found"), "{screen}");
    env.key(KeyCode::Esc);
    assert_eq!(env.folder_names(), all);
    // Every word has to be found, each anywhere.
    env.key(KeyCode::Char('/'));
    env.type_text("10.0 postgres");
    assert_eq!(env.folder_names(), ["prod", "  db1"]);
    env.key(KeyCode::Esc);
    // A folder that is found shows all it holds. Tab keeps the result.
    env.ctrl('f');
    env.type_text("prod");
    assert_eq!(env.folder_names(), ["prod", "  web1", "  db1"]);
    env.key(KeyCode::Tab);
    assert!(!env.app.sidebar.filtering && env.app.sidebar.filter == "prod");
    assert!(env.screen().contains("2 found"));
    env.key(KeyCode::Esc);
    assert_eq!(env.folder_names(), all);
    env.key(KeyCode::Char('/'));
    env.type_text("zzz");
    assert!(env.screen().contains("Nothing found."));
    env.key(KeyCode::Esc);

    // A click on the search line starts it; Enter opens what was found.
    let line = env.app.geom.sidebar_search;
    env.click(MouseButton::Left, line.x + 3, line.y);
    assert!(env.app.sidebar.filtering);
    env.type_text("lab");
    assert_eq!(env.folder_names(), ["lab"]);
    env.key(KeyCode::Enter);
    assert_eq!(env.app.tabs.len(), 1, "the connection was opened");
    assert!(!env.app.sidebar.filtering && env.app.sidebar.filter.is_empty());
    assert_eq!(env.folder_names(), all);
    assert_eq!(env.app.window_title(), "lab - Alis");
}

#[test]
fn stored_password_is_shown_only_with_a_master_password() {
    let mut env = setup("reveal", false);
    env.app.config.nodes = vec![crate::config::Node::Host(env.host(Backend::Native))];

    // No vault at all: explained, with the way to a master password.
    env.key(KeyCode::Char('p'));
    let screen = env.screen();
    assert!(screen.contains("A master password is needed") && screen.contains("no password vault yet"), "{screen}");
    env.key(KeyCode::Char('y'));
    assert!(env.screen().contains("Create password vault"));
    env.key(KeyCode::Esc);
    assert!(env.app.modals.is_empty());

    // A vault that opens by itself (no master password): refused as well.
    env.app.vault.create("").unwrap();
    env.app.vault.set("host-1", Secret { password: PASSWORD.into(), passphrase: "key-phrase".into() }).unwrap();
    assert!(env.app.vault.is_unlocked() && env.app.vault.is_keyfile());
    env.key(KeyCode::Char('p'));
    let screen = env.screen();
    assert!(screen.contains("A master password is needed") && screen.contains("opens by itself"), "{screen}");
    assert!(!screen.contains(PASSWORD));
    // "Set master password" leads to the form for it.
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("Vault master password"));
    env.type_text("master-pw");
    env.key(KeyCode::Tab);
    env.type_text("master-pw");
    env.key(KeyCode::Enter);
    assert!(env.app.modals.is_empty() && !env.app.vault.is_keyfile(), "{}", env.screen());

    // A locked vault is opened first, then the password is shown.
    env.app.vault.lock();
    env.key(KeyCode::Char('p'));
    assert!(!env.screen().contains(PASSWORD));
    env.type_text("master-pw");
    env.key(KeyCode::Enter);
    let screen = env.screen();
    assert!(screen.contains("Stored for testbox"), "{screen}");
    assert!(screen.contains(&format!("Password:  {PASSWORD}")) && screen.contains("Key passphrase:  key-phrase"));
    // "Copy" takes the password; closing leaves nothing of it on screen.
    env.key(KeyCode::Char('c'));
    assert_eq!(env.app.clipboard.as_deref(), Some(PASSWORD));
    assert!(env.app.modals.is_empty() && !env.screen().contains(PASSWORD));
    env.key(KeyCode::Char('p'));
    assert!(env.screen().contains(PASSWORD));
    env.key(KeyCode::Esc);
    assert!(env.app.modals.is_empty() && !env.screen().contains(PASSWORD));

    // The context menu has it too; a connection without one says so.
    env.app.vault.remove("host-1").unwrap();
    let list = env.app.geom.sidebar_list;
    env.click(MouseButton::Right, list.x + 3, list.y);
    assert!(env.screen().contains("Show password"));
    let Some(Modal::Menu(menu)) = env.app.modals.last() else { panic!("expected a menu") };
    let entry = menu.items.iter().position(|(label, _)| label == "Show password").unwrap();
    let rect = env.app.geom.menu_items[entry].0;
    env.click(MouseButton::Left, rect.x + 2, rect.y);
    assert!(env.app.modals.is_empty());
    assert!(env.status_bar(110).0.contains("No password is stored for 'testbox'"));
}

#[test]
fn scrollback_search_finds_scrolls_and_highlights() {
    let mut env = setup("search", false);
    env.app.config.settings.shell = say("ready");
    env.app.open_local(Place::NewTab);
    env.pump("pty exit", |e| e.screen().contains("closed"));
    let pane = env.app.focused_pane().unwrap();
    let mut text = String::new();
    for i in 0..200 {
        let mark = if [7, 99, 198].contains(&i) { " a Needle here" } else { "" };
        text.push_str(&format!("row {i}{mark}\r\n"));
    }
    env.app.handle(AppEvent::Output(pane, text.into_bytes()));
    // Prefix F3 opens the search bar in the pane's bottom border.
    env.ctrl('b');
    env.key(KeyCode::F(3));
    let screen = env.screen();
    assert!(screen.contains("Search:") && screen.contains("type what to find"), "{screen}");
    assert!(env.status_bar(110).0.contains("type to search this pane"));
    // Typing searches at once, whatever the case; the newest hit comes first.
    env.type_text("needle");
    let screen = env.screen();
    assert!(screen.contains("Search: needle") && screen.contains(" 3/3 "), "{screen}");
    assert!(screen.contains("row 198 a Needle here") && term(&mut env, pane).parser.screen().scrollback() == 0);
    // Enter: the one before, scrolled into view and marked.
    env.key(KeyCode::Enter);
    let buf = env.buffer(110);
    let accent = env.app.theme.accent;
    let rows: Vec<(String, String)> = (0..buf.area.height)
        .map(|y| {
            let cells = (0..buf.area.width).map(|x| &buf[(x, y)]);
            let marked = cells.clone().filter(|c| c.bg == accent).map(|c| c.symbol()).collect();
            (cells.map(|c| c.symbol()).collect(), marked)
        })
        .collect();
    let row = rows.iter().find(|(text, _)| text.contains("row 99 a Needle here")).expect("the hit is on screen");
    assert_eq!(row.1, "Needle", "the hit is marked, and nothing else in its line");
    assert!(rows.iter().any(|(text, _)| text.contains(" 2/3 ")));
    assert!(term(&mut env, pane).parser.screen().scrollback() > 0);
    env.key(KeyCode::Up);
    assert!(env.screen().contains("row 7 a Needle here") && env.screen().contains(" 1/3 "));
    // Past the oldest it starts again from the newest, and says so.
    env.key(KeyCode::F(3));
    assert!(env.screen().contains(" 3/3 ") && env.screen().contains("row 198 a Needle here"));
    assert!(env.status_bar(110).0.contains("Search went round"));
    env.key(KeyCode::Down);
    assert!(env.screen().contains(" 1/3 "));
    env.key(KeyCode::Down);
    assert!(env.screen().contains(" 2/3 ") && env.screen().contains("row 99 a Needle here"));

    // Nothing of the typing reaches the pane; what is not there is said.
    env.type_text("x");
    assert!(env.screen().contains("not found"));
    env.key(KeyCode::Backspace);
    assert!(env.screen().contains("/3 "));
    // New output is searched as it comes.
    env.app.handle(AppEvent::Output(pane, b"one more needle\r\n".to_vec()));
    let _ = env.screen();
    assert_eq!(term(&mut env, pane).search.as_ref().unwrap().hits.len(), 4);

    // Esc closes the bar; the next search starts with the same text.
    env.key(KeyCode::Esc);
    assert!(term(&mut env, pane).search.is_none() && !env.screen().contains("Search:"));
    env.ctrl('b');
    env.key(KeyCode::Char('/'));
    assert!(env.screen().contains("Search: needle"));
    env.key(KeyCode::Esc);

    // Only terminal panes can be searched.
    env.app.close_pane(pane);
    env.ctrl('b');
    env.key(KeyCode::F(3));
    assert!(env.status_bar(110).0.contains("Search works in terminal panes"));
}

#[test]
fn external_programs_run_in_panes_and_windows() {
    use crate::config::{Node, Tool, ToolPlace};
    let mut env = setup("tools", false);
    env.app.config.file = Some(env.dir.join("config.json"));
    env.app.config.nodes = vec![Node::Host(Host { port: 2222, ..env.host(Backend::Native) })];

    // Sidebar "o": the list of programs, empty so far. Add one.
    env.key(KeyCode::Char('o'));
    let screen = env.screen();
    assert!(screen.contains("Open testbox with") && screen.contains("Add a program ..."), "{screen}");
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("New external program"));
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("Name and command are both required"));
    env.type_text("hello");
    env.key(KeyCode::Tab);
    env.type_text(&say("hi-{host}-{port}-{user}-{target}"));
    env.key(KeyCode::Enter);
    assert!(env.app.modals.is_empty(), "{}", env.screen());
    assert_eq!(env.app.config.tools.len(), 1);
    assert!(env.app.config.tools[0].place == ToolPlace::Tab);
    assert!(std::fs::read_to_string(env.dir.join("config.json")).unwrap().contains("\"tools\""));

    // It runs in a tab of its own, the connection's details filled in.
    env.key(KeyCode::Char('o'));
    assert!(env.screen().contains("e edit  d remove"));
    env.key(KeyCode::Enter);
    env.pump("the program's output", |e| e.screen().contains("hi-127.0.0.1-2222-tester-tester@127.0.0.1"));
    assert_eq!(env.app.tabs.len(), 1);
    assert_eq!(env.app.window_title(), "hello testbox - Alis");
    env.pump("the program's end", |e| all_ended(e));

    // The prefix has the list for the host of the focused pane.
    env.ctrl('b');
    env.key(KeyCode::Char('e'));
    assert!(env.screen().contains("Open testbox with"));
    // "e" changes the selected program: have it run in a split.
    env.key(KeyCode::Char('e'));
    assert!(env.screen().contains("Edit external program"));
    env.key(KeyCode::Tab);
    env.key(KeyCode::Tab);
    env.key(KeyCode::Right);
    env.key(KeyCode::Enter);
    assert!(env.app.config.tools.len() == 1 && env.app.config.tools[0].place == ToolPlace::Split);
    env.ctrl('b');
    env.key(KeyCode::Char('e'));
    env.key(KeyCode::Enter);
    assert_eq!((env.app.tabs.len(), env.app.panes.len()), (1, 2), "a second pane in the same tab");
    env.pump("both programs' ends", |e| all_ended(e));

    // {password}: only from a vault with a master password that is open.
    env.app.config.tools.push(Tool { name: "pw".into(), command: say("pw={password}"), place: ToolPlace::Tab });
    env.app.focus = crate::app::Focus::Sidebar;
    env.key(KeyCode::Char('o'));
    env.key(KeyCode::Down);
    env.key(KeyCode::Enter);
    assert!(env.screen().contains("A master password is needed"));
    env.key(KeyCode::Esc);
    assert_eq!(env.app.tabs.len(), 1, "nothing was started");
    env.store_password();
    env.key(KeyCode::Char('o'));
    env.key(KeyCode::Down);
    env.key(KeyCode::Enter);
    env.pump("the password reaches the program", |e| e.screen().contains(&format!("pw={PASSWORD}")));
    // (The command line the pane shows has dots in its place.)
    assert!(env.screen().contains("pw=\u{2022}\u{2022}\u{2022}\u{2022}"), "{}", env.screen());
    env.pump("the program's end", |e| all_ended(e));

    // A program with a window of its own is started and left alone.
    let quiet = if cfg!(windows) { "cmd /c exit" } else { "true" };
    env.app.config.tools.push(Tool { name: "gui".into(), command: quiet.into(), place: ToolPlace::Window });
    env.app.config.tools.push(Tool {
        name: "broken".into(),
        command: "alis-no-such-program {host}".into(),
        place: ToolPlace::Window,
    });
    let (tabs, panes) = (env.app.tabs.len(), env.app.panes.len());
    let pick = |env: &mut Env, index: usize| {
        env.app.focus = crate::app::Focus::Sidebar;
        env.key(KeyCode::Char('o'));
        for _ in 0..index {
            env.key(KeyCode::Down);
        }
        env.key(KeyCode::Enter);
    };
    pick(&mut env, 2);
    assert!(env.status_bar(110).0.contains("Started gui"), "{}", env.status_bar(110).0);
    pick(&mut env, 3);
    assert!(env.status_bar(110).0.contains("cannot start 'alis-no-such-program'"), "{}", env.status_bar(110).0);
    assert_eq!((env.app.tabs.len(), env.app.panes.len()), (tabs, panes));

    // Without a connection, only programs that need none can be started.
    env.app.config.nodes.clear();
    env.app.focus = crate::app::Focus::Sidebar;
    env.key(KeyCode::Char('o'));
    assert!(env.screen().contains("External programs"));
    env.key(KeyCode::Enter);
    assert!(env.status_bar(110).0.contains("'hello' is for a connection"));

    // "d" removes one, after asking.
    env.key(KeyCode::Char('o'));
    env.key(KeyCode::Char('d'));
    assert!(env.screen().contains("Remove the program 'hello'?"));
    env.key(KeyCode::Char('y'));
    assert_eq!(env.app.config.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["pw", "gui", "broken"]);
}

#[test]
fn window_title_names_the_active_tab() {
    let mut env = setup("title", false);
    assert_eq!(env.app.window_title(), "Alis");
    env.app.config.settings.shell = say("ready");
    env.app.open_local(Place::NewTab);
    assert_eq!(env.app.window_title(), "local shell - Alis");
    env.app.open_local(Place::NewTab);
    assert_eq!(env.app.window_title(), "local shell (2/2) - Alis");
    env.ctrl('b');
    env.key(KeyCode::Char('1'));
    assert_eq!(env.app.window_title(), "local shell (1/2) - Alis");
    env.pump("pty exits", |e| {
        e.ctrl('b');
        e.key(KeyCode::Char('n'));
        e.screen().contains("closed")
    });
    env.pump("pty exits", |e| {
        e.ctrl('b');
        e.key(KeyCode::Char('n'));
        e.screen().contains("closed")
    });
}
