//! SFTP file transfer: a background worker speaking SFTP over the built-in
//! client, plus the state of the two-panel (local | remote) file browser.

use crate::config::Host;
use crate::event::{AppEvent, Events};
use crate::layout::PaneId;
use crate::session::Status;
use crate::session::native::{self, Creds};
use anyhow::{Context, Result, anyhow, bail};
use russh::Disconnect;
use russh_sftp::client::SftpSession;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub name: String,
    pub done: u64,
    pub total: u64,
    pub file: usize,
    pub files: usize,
    pub upload: bool,
}

pub enum SftpCmd {
    List(String),
    Download { remote: String, is_dir: bool, local_dir: PathBuf },
    Upload { local: PathBuf, remote_dir: String },
    Mkdir(String),
    Remove { path: String, is_dir: bool },
    Rename { from: String, to: String },
}

pub enum SftpEvent {
    Ready { home: String },
    Listing { path: String, entries: Vec<Entry> },
    Progress(Progress),
    /// A transfer finished.
    Done { message: String },
    /// The remote directory was modified (mkdir / delete / rename).
    Changed(String),
    Error(String),
}

struct Worker {
    pane: PaneId,
    events: Events,
    cancel: Arc<AtomicBool>,
}

impl Worker {
    fn emit(&self, ev: SftpEvent) {
        let _ = self.events.send(AppEvent::Sftp(self.pane, ev));
    }

    fn check_cancel(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            bail!("transfer cancelled");
        }
        Ok(())
    }
}

pub fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

pub fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => trimmed[..i].to_string(),
    }
}

fn base_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

/// Names coming from the server are untrusted: never let one escape the
/// directory we are writing into.
fn safe_name(name: &str) -> bool {
    !(name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']))
}

fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

async fn list(sftp: &SftpSession, path: &str) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for e in sftp.read_dir(path).await.with_context(|| format!("cannot list {path}"))? {
        let md = e.metadata();
        let is_link = md.is_symlink();
        let mut is_dir = md.is_dir();
        if is_link {
            if let Ok(target) = sftp.metadata(e.path()).await {
                is_dir = target.is_dir();
            }
        }
        entries.push(Entry {
            name: e.file_name(),
            is_dir,
            is_link,
            size: md.len(),
            mtime: md.mtime.map(u64::from),
        });
    }
    sort_entries(&mut entries);
    Ok(entries)
}

async fn download(w: &Worker, sftp: &SftpSession, remote: &str, is_dir: bool, local_dir: &Path) -> Result<String> {
    let name = base_name(remote).to_string();
    if !safe_name(&name) {
        bail!("refusing unsafe file name {name:?}");
    }
    // Plan: (remote path, local path, size)
    let mut files: Vec<(String, PathBuf, u64)> = Vec::new();
    if is_dir {
        let mut stack = vec![(remote.to_string(), local_dir.join(&name))];
        while let Some((rdir, ldir)) = stack.pop() {
            w.check_cancel()?;
            tokio::fs::create_dir_all(&ldir).await?;
            for e in sftp.read_dir(rdir.as_str()).await? {
                let child = e.file_name();
                if !safe_name(&child) {
                    continue;
                }
                let md = e.metadata();
                let rpath = join_remote(&rdir, &child);
                if md.is_dir() {
                    stack.push((rpath, ldir.join(&child)));
                } else if md.is_regular() {
                    files.push((rpath, ldir.join(&child), md.len()));
                }
            }
        }
    } else {
        let size = sftp.metadata(remote).await?.len();
        files.push((remote.to_string(), local_dir.join(&name), size));
    }

    let total: u64 = files.iter().map(|f| f.2).sum();
    let count = files.len();
    let mut done = 0u64;
    let mut last = Instant::now() - Duration::from_secs(1);
    let mut buf = vec![0u8; 256 * 1024];
    for (i, (rpath, lpath, _)) in files.iter().enumerate() {
        let mut src = sftp.open(rpath.as_str()).await.with_context(|| format!("cannot open {rpath}"))?;
        let mut dst = tokio::fs::File::create(lpath)
            .await
            .with_context(|| format!("cannot create {}", lpath.display()))?;
        loop {
            if w.cancel.load(Ordering::Relaxed) {
                drop(dst);
                let _ = tokio::fs::remove_file(lpath).await;
                bail!("transfer cancelled");
            }
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await?;
            done += n as u64;
            if last.elapsed() > Duration::from_millis(80) {
                last = Instant::now();
                w.emit(SftpEvent::Progress(Progress {
                    name: base_name(rpath).to_string(),
                    done,
                    total: total.max(done),
                    file: i + 1,
                    files: count,
                    upload: false,
                }));
            }
        }
        dst.flush().await?;
    }
    Ok(format!("Downloaded {name} ({count} file(s), {})", human_size(done)))
}

async fn upload(w: &Worker, sftp: &SftpSession, local: &Path, remote_dir: &str) -> Result<String> {
    let name = local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow!("nothing to upload"))?;
    let meta = tokio::fs::metadata(local).await?;
    let mut files: Vec<(PathBuf, String, u64)> = Vec::new();
    if meta.is_dir() {
        let mut stack = vec![(local.to_path_buf(), join_remote(remote_dir, &name))];
        while let Some((ldir, rdir)) = stack.pop() {
            w.check_cancel()?;
            if !sftp.try_exists(rdir.as_str()).await.unwrap_or(false) {
                sftp.create_dir(rdir.as_str()).await.with_context(|| format!("cannot create {rdir}"))?;
            }
            let mut rd = tokio::fs::read_dir(&ldir).await?;
            while let Some(e) = rd.next_entry().await? {
                let child = e.file_name().to_string_lossy().into_owned();
                let Ok(md) = tokio::fs::metadata(e.path()).await else { continue };
                if md.is_dir() {
                    stack.push((e.path(), join_remote(&rdir, &child)));
                } else if md.is_file() {
                    files.push((e.path(), join_remote(&rdir, &child), md.len()));
                }
            }
        }
    } else {
        files.push((local.to_path_buf(), join_remote(remote_dir, &name), meta.len()));
    }

    let total: u64 = files.iter().map(|f| f.2).sum();
    let count = files.len();
    let mut done = 0u64;
    let mut last = Instant::now() - Duration::from_secs(1);
    let mut buf = vec![0u8; 256 * 1024];
    for (i, (lpath, rpath, _)) in files.iter().enumerate() {
        let mut src = tokio::fs::File::open(lpath)
            .await
            .with_context(|| format!("cannot open {}", lpath.display()))?;
        let mut dst = sftp.create(rpath.as_str()).await.with_context(|| format!("cannot create {rpath}"))?;
        loop {
            if w.cancel.load(Ordering::Relaxed) {
                let _ = dst.shutdown().await;
                let _ = sftp.remove_file(rpath.as_str()).await;
                bail!("transfer cancelled");
            }
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await?;
            done += n as u64;
            if last.elapsed() > Duration::from_millis(80) {
                last = Instant::now();
                w.emit(SftpEvent::Progress(Progress {
                    name: base_name(rpath).to_string(),
                    done,
                    total: total.max(done),
                    file: i + 1,
                    files: count,
                    upload: true,
                }));
            }
        }
        dst.flush().await?;
        dst.shutdown().await?;
    }
    Ok(format!("Uploaded {name} ({count} file(s), {})", human_size(done)))
}

async fn remove(w: &Worker, sftp: &SftpSession, path: &str, is_dir: bool) -> Result<()> {
    if !is_dir {
        return Ok(sftp.remove_file(path).await?);
    }
    let mut dirs = vec![path.to_string()];
    let mut i = 0;
    while i < dirs.len() {
        w.check_cancel()?;
        let dir = dirs[i].clone();
        i += 1;
        for e in sftp.read_dir(dir.as_str()).await? {
            let child = e.file_name();
            if !safe_name(&child) {
                continue;
            }
            let rpath = join_remote(&dir, &child);
            // Do not follow symlinks: remove the link itself.
            if e.metadata().is_dir() {
                dirs.push(rpath);
            } else {
                sftp.remove_file(rpath.as_str()).await?;
            }
        }
    }
    for dir in dirs.iter().rev() {
        sftp.remove_dir(dir.as_str()).await?;
    }
    Ok(())
}

async fn run(creds: Creds, w: Worker, mut rx: UnboundedReceiver<SftpCmd>) -> Result<()> {
    let handle = tokio::select! {
        h = native::connect(&creds, w.pane, &w.events) => h?,
        _ = async { while rx.recv().await.is_some() {} } => return Ok(()),
    };
    let channel = handle.channel_open_session().await?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .context("server refused the sftp subsystem")?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| anyhow!("sftp initialisation failed: {e}"))?;
    let home = sftp
        .canonicalize(".")
        .await
        .unwrap_or_else(|_| "/".into());
    let _ = w.events.send(AppEvent::Connected(w.pane));
    w.emit(SftpEvent::Ready { home });

    while let Some(cmd) = rx.recv().await {
        w.cancel.store(false, Ordering::Relaxed);
        let result: Result<()> = async {
            match cmd {
                SftpCmd::List(path) => {
                    let path = sftp
                        .canonicalize(path.as_str())
                        .await
                        .unwrap_or(path);
                    let entries = list(&sftp, &path).await?;
                    w.emit(SftpEvent::Listing { path, entries });
                }
                SftpCmd::Download { remote, is_dir, local_dir } => {
                    let message = download(&w, &sftp, &remote, is_dir, &local_dir).await?;
                    w.emit(SftpEvent::Done { message });
                }
                SftpCmd::Upload { local, remote_dir } => {
                    let message = upload(&w, &sftp, &local, &remote_dir).await?;
                    w.emit(SftpEvent::Done { message });
                }
                SftpCmd::Mkdir(path) => {
                    sftp.create_dir(path.as_str()).await?;
                    w.emit(SftpEvent::Changed(format!("Created {path}")));
                }
                SftpCmd::Remove { path, is_dir } => {
                    remove(&w, &sftp, &path, is_dir).await?;
                    w.emit(SftpEvent::Changed(format!("Deleted {path}")));
                }
                SftpCmd::Rename { from, to } => {
                    sftp.rename(from.as_str(), to.as_str()).await?;
                    w.emit(SftpEvent::Changed(format!("Renamed to {to}")));
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            if handle.is_closed() {
                return Err(e.context("connection lost"));
            }
            w.emit(SftpEvent::Error(format!("{e:#}")));
        }
    }
    let _ = sftp.close().await;
    let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
    Ok(())
}

pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n}B") } else { format!("{v:.1}{}", UNITS[u]) }
}

// ---------------------------------------------------------------------------
// Browser state (UI model)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Local,
    Remote,
}

/// What the file list is ordered by. Directories always come first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    /// A to Z.
    #[default]
    Name,
    /// Largest first.
    Size,
    /// Newest first.
    Time,
}

/// Case-insensitive match of a file name against the filter: a plain
/// substring, or a glob when the pattern contains `*` or `?`.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    if pattern.is_empty() {
        return true;
    }
    if !pattern.iter().any(|c| matches!(c, '*' | '?')) {
        return name.windows(pattern.len()).any(|w| w == pattern.as_slice());
    }
    // Iterative glob with backtracking to the last `*`.
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((sp, sn)) = star {
            p = sp + 1;
            n = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

pub struct Panel {
    pub path: String,
    /// What is shown: "..", then the filtered and sorted listing.
    pub entries: Vec<Entry>,
    pub sel: usize,
    pub scroll: usize,
    pub sort: SortKey,
    pub reverse: bool,
    pub filter: String,
    /// The filter is being typed.
    pub filtering: bool,
    pub show_hidden: bool,
    /// The complete listing of `path`.
    all: Vec<Entry>,
    has_parent: bool,
}

impl Default for Panel {
    fn default() -> Panel {
        Panel {
            path: String::new(),
            entries: Vec::new(),
            sel: 0,
            scroll: 0,
            sort: SortKey::Name,
            reverse: false,
            filter: String::new(),
            filtering: false,
            show_hidden: true,
            all: Vec::new(),
            has_parent: false,
        }
    }
}

impl Panel {
    pub fn selected(&self) -> Option<&Entry> {
        self.entries.get(self.sel)
    }

    pub fn move_sel(&mut self, delta: isize) {
        if self.entries.is_empty() {
            self.sel = 0;
            return;
        }
        let max = self.entries.len() as isize - 1;
        self.sel = (self.sel as isize + delta).clamp(0, max) as usize;
    }

    /// Number of entries in the directory, before filtering.
    pub fn total(&self) -> usize {
        self.all.len()
    }

    /// Number of entries shown (not counting "..").
    pub fn shown(&self) -> usize {
        self.entries.len() - usize::from(self.has_parent && !self.entries.is_empty())
    }

    fn set(&mut self, path: String, entries: Vec<Entry>, has_parent: bool) {
        // Keep the cursor on the same name across refreshes.
        let keep = if self.path == path { self.selected().map(|e| e.name.clone()) } else { None };
        if self.path != path {
            self.scroll = 0;
            self.filter.clear();
            self.filtering = false;
        }
        self.path = path;
        self.all = entries;
        self.has_parent = has_parent;
        self.rebuild(keep);
    }

    fn rebuild(&mut self, keep: Option<String>) {
        let mut shown: Vec<Entry> = self
            .all
            .iter()
            .filter(|e| (self.show_hidden || !e.name.starts_with('.')) && name_matches(&self.filter, &e.name))
            .cloned()
            .collect();
        let (key, reverse) = (self.sort, self.reverse);
        shown.sort_by(|a, b| {
            let by_name = || a.name.to_lowercase().cmp(&b.name.to_lowercase());
            let order = match key {
                SortKey::Name => by_name(),
                SortKey::Size => b.size.cmp(&a.size).then_with(by_name),
                SortKey::Time => b.mtime.cmp(&a.mtime).then_with(by_name),
            };
            let order = if reverse { order.reverse() } else { order };
            b.is_dir.cmp(&a.is_dir).then(order)
        });
        if self.has_parent {
            shown.insert(
                0,
                Entry { name: "..".into(), is_dir: true, is_link: false, size: 0, mtime: None },
            );
        }
        self.sel = keep
            .and_then(|name| shown.iter().position(|e| e.name == name))
            .unwrap_or(0)
            .min(shown.len().saturating_sub(1));
        self.entries = shown;
    }

    /// Re-apply sorting and filtering, keeping the cursor where it is.
    pub fn refresh_view(&mut self) {
        let keep = self.selected().map(|e| e.name.clone());
        self.rebuild(keep);
    }

    /// Sort by `key`; choosing the current key again flips the order.
    pub fn set_sort(&mut self, key: SortKey) {
        if self.sort == key {
            self.reverse = !self.reverse;
        } else {
            self.sort = key;
            self.reverse = false;
        }
        self.refresh_view();
    }

    pub fn cycle_sort(&mut self) {
        self.sort = match self.sort {
            SortKey::Name => SortKey::Size,
            SortKey::Size => SortKey::Time,
            SortKey::Time => SortKey::Name,
        };
        self.reverse = false;
        self.refresh_view();
    }
}

/// List a local directory. The empty path means "the list of drives"
/// (Windows) or the filesystem root elsewhere.
fn list_local(path: &str) -> Result<(String, Vec<Entry>, bool)> {
    if path.is_empty() {
        if cfg!(windows) {
            let entries = (b'A'..=b'Z')
                .map(|c| format!("{}:\\", c as char))
                .filter(|d| Path::new(d).exists())
                .map(|name| Entry { name, is_dir: true, is_link: false, size: 0, mtime: None })
                .collect();
            return Ok((String::new(), entries, false));
        }
        return list_local("/");
    }
    let dir = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let mut entries = Vec::new();
    for e in std::fs::read_dir(&dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let Ok(e) = e else { continue };
        let link = e.file_type().map(|t| t.is_symlink()).unwrap_or(false);
        let Ok(md) = std::fs::metadata(e.path()).or_else(|_| e.metadata()) else { continue };
        entries.push(Entry {
            name: e.file_name().to_string_lossy().into_owned(),
            is_dir: md.is_dir(),
            is_link: link,
            size: md.len(),
            mtime: md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs()),
        });
    }
    sort_entries(&mut entries);
    let shown = display_local(&dir);
    let has_parent = dir.parent().is_some() || cfg!(windows);
    Ok((shown, entries, has_parent))
}

/// Strip the `\\?\` verbatim prefix Windows canonicalization adds.
fn display_local(path: &Path) -> String {
    let s = path.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => rest.to_string(),
        _ => s.into_owned(),
    }
}

pub struct Browser {
    pub host: Host,
    pub status: Status,
    pub local: Panel,
    pub remote: Panel,
    pub active: Which,
    pub progress: Option<Progress>,
    pub message: String,
    pub is_error: bool,
    pub busy: bool,
    /// The remote home directory (what `~` means on the remote side).
    pub home: String,
    /// Remote directory to show first instead of the home directory.
    start: Option<String>,
    tx: Option<UnboundedSender<SftpCmd>>,
    cancel: Arc<AtomicBool>,
}

impl Browser {
    pub fn open(
        pane: PaneId,
        creds: Creds,
        rt: &tokio::runtime::Handle,
        events: Events,
        start: Option<String>,
    ) -> Browser {
        let (tx, rx) = unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = Worker { pane, events: events.clone(), cancel: cancel.clone() };
        let host = creds.host.clone();
        rt.spawn(async move {
            let result = run(creds, worker, rx).await;
            let _ = events.send(AppEvent::Closed(pane, result.err().map(|e| format!("{e:#}"))));
        });
        let mut browser = Browser {
            host,
            status: Status::Connecting,
            local: Panel::default(),
            remote: Panel::default(),
            active: Which::Remote,
            progress: None,
            message: "Connecting ...".into(),
            is_error: false,
            busy: false,
            home: String::new(),
            start,
            tx: Some(tx),
            cancel,
        };
        let start = std::env::current_dir()
            .ok()
            .or_else(crate::config::home_dir)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        browser.load_local(&start);
        browser
    }

    fn send(&mut self, cmd: SftpCmd) {
        match &self.tx {
            Some(tx) if tx.send(cmd).is_ok() => {}
            _ => self.error("not connected"),
        }
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.message = text.into();
        self.is_error = false;
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.message = text.into();
        self.is_error = true;
    }

    pub fn panel(&self) -> &Panel {
        match self.active {
            Which::Local => &self.local,
            Which::Remote => &self.remote,
        }
    }

    pub fn panel_mut(&mut self) -> &mut Panel {
        match self.active {
            Which::Local => &mut self.local,
            Which::Remote => &mut self.remote,
        }
    }

    pub fn load_local(&mut self, path: &str) {
        match list_local(path) {
            Ok((shown, entries, has_parent)) => self.local.set(shown, entries, has_parent),
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    pub fn refresh(&mut self) {
        let local = self.local.path.clone();
        self.load_local(&local);
        if self.status == Status::Connected {
            let remote = self.remote.path.clone();
            self.send(SftpCmd::List(remote));
        }
    }

    pub fn on_event(&mut self, ev: SftpEvent) {
        match ev {
            SftpEvent::Ready { home } => {
                self.status = Status::Connected;
                self.home = home;
                self.info(format!("Connected to {}", self.host.display()));
                let first = match &self.start {
                    Some(dir) => self.resolve_remote(dir),
                    None => self.home.clone(),
                };
                self.send(SftpCmd::List(first));
            }
            SftpEvent::Listing { path, entries } => {
                self.start = None;
                let has_parent = path != "/";
                self.remote.set(path, entries, has_parent);
            }
            SftpEvent::Progress(p) => {
                self.busy = true;
                self.progress = Some(p);
            }
            SftpEvent::Done { message } => {
                self.busy = false;
                self.progress = None;
                self.info(message);
                self.refresh();
            }
            SftpEvent::Changed(message) => {
                self.busy = false;
                self.info(message);
                self.refresh();
            }
            SftpEvent::Error(e) => {
                self.busy = false;
                self.progress = None;
                if let Some(dir) = self.start.take() {
                    // The directory we were asked to start in is not there.
                    self.error(format!("{dir} could not be opened ({e}): showing the home directory"));
                    let home = self.home.clone();
                    self.send(SftpCmd::List(home));
                } else {
                    self.error(e);
                    self.refresh();
                }
            }
        }
    }

    pub fn closed(&mut self, error: Option<String>) {
        self.tx = None;
        self.busy = false;
        self.progress = None;
        match &error {
            Some(e) => self.error(format!("Disconnected: {e}")),
            None => self.info("Disconnected"),
        }
        self.status = Status::Closed(error);
    }

    /// What a typed remote path means: `~` is the home directory, anything
    /// not starting with `/` is relative to the directory shown.
    fn resolve_remote(&self, input: &str) -> String {
        if input == "~" {
            self.home.clone()
        } else if let Some(rest) = input.strip_prefix("~/") {
            join_remote(&self.home, rest)
        } else if input.starts_with('/') {
            input.to_string()
        } else if self.remote.path.is_empty() {
            join_remote(&self.home, input)
        } else {
            join_remote(&self.remote.path, input)
        }
    }

    /// Show the directory the user typed, on the given side.
    pub fn goto(&mut self, which: Which, input: &str) {
        let input = input.trim();
        if input.is_empty() {
            return;
        }
        // A failure shows up in the message line; the panel stays where it is.
        self.info("");
        match which {
            Which::Local => {
                let typed = crate::config::expand_tilde(input);
                let path = if typed.is_absolute() || self.local.path.is_empty() {
                    typed
                } else {
                    Path::new(&self.local.path).join(typed)
                };
                self.load_local(&path.to_string_lossy());
            }
            Which::Remote => {
                let path = self.resolve_remote(input);
                self.send(SftpCmd::List(path));
            }
        }
    }

    /// Enter the selected directory.
    pub fn enter(&mut self) {
        let Some(entry) = self.panel().selected().cloned() else { return };
        if !entry.is_dir {
            return;
        }
        if entry.name == ".." {
            return self.go_up();
        }
        match self.active {
            Which::Local => {
                let path = if self.local.path.is_empty() {
                    entry.name
                } else {
                    Path::new(&self.local.path).join(&entry.name).to_string_lossy().into_owned()
                };
                self.load_local(&path);
            }
            Which::Remote => {
                let path = join_remote(&self.remote.path, &entry.name);
                self.send(SftpCmd::List(path));
            }
        }
    }

    pub fn go_up(&mut self) {
        match self.active {
            Which::Local => {
                let parent = Path::new(&self.local.path)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let from = self.local.path.clone();
                self.load_local(&parent);
                // Put the cursor on the directory we just left.
                let name = Path::new(&from)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(from);
                if let Some(i) = self.local.entries.iter().position(|e| e.name == name) {
                    self.local.sel = i;
                }
            }
            Which::Remote => {
                let parent = remote_parent(&self.remote.path);
                self.send(SftpCmd::List(parent));
            }
        }
    }

    /// Copy the selected entry to the directory shown in the other panel.
    pub fn transfer(&mut self) {
        if self.status != Status::Connected {
            return self.error("not connected");
        }
        if self.busy {
            return self.error("a transfer is already running (Esc cancels it)");
        }
        let Some(entry) = self.panel().selected().cloned() else { return };
        if entry.name == ".." {
            return;
        }
        match self.active {
            Which::Remote => {
                if self.local.path.is_empty() {
                    return self.error("choose a local directory first");
                }
                self.busy = true;
                self.info(format!("Downloading {} ...", entry.name));
                self.send(SftpCmd::Download {
                    remote: join_remote(&self.remote.path, &entry.name),
                    is_dir: entry.is_dir,
                    local_dir: PathBuf::from(&self.local.path),
                });
            }
            Which::Local => {
                if self.local.path.is_empty() {
                    return self.error("cannot upload a whole drive");
                }
                self.busy = true;
                self.info(format!("Uploading {} ...", entry.name));
                self.send(SftpCmd::Upload {
                    local: Path::new(&self.local.path).join(&entry.name),
                    remote_dir: self.remote.path.clone(),
                });
            }
        }
    }

    pub fn cancel(&mut self) {
        if self.busy {
            self.cancel.store(true, Ordering::Relaxed);
            self.info("Cancelling ...");
        }
    }

    pub fn mkdir(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        match self.active {
            Which::Local => {
                if self.local.path.is_empty() {
                    return;
                }
                match std::fs::create_dir(Path::new(&self.local.path).join(name)) {
                    Ok(()) => self.info(format!("Created {name}")),
                    Err(e) => self.error(e.to_string()),
                }
                self.refresh();
            }
            Which::Remote => self.send(SftpCmd::Mkdir(join_remote(&self.remote.path, name))),
        }
    }

    pub fn rename(&mut self, from: &str, to: &str) {
        let to = to.trim();
        if to.is_empty() || to == from {
            return;
        }
        match self.active {
            Which::Local => {
                let dir = Path::new(&self.local.path);
                match std::fs::rename(dir.join(from), dir.join(to)) {
                    Ok(()) => self.info(format!("Renamed to {to}")),
                    Err(e) => self.error(e.to_string()),
                }
                self.refresh();
            }
            Which::Remote => self.send(SftpCmd::Rename {
                from: join_remote(&self.remote.path, from),
                to: join_remote(&self.remote.path, to),
            }),
        }
    }

    pub fn delete(&mut self, which: Which, name: &str, is_dir: bool) {
        match which {
            Which::Local => {
                if self.local.path.is_empty() {
                    return;
                }
                let path = Path::new(&self.local.path).join(name);
                let result =
                    if is_dir { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
                match result {
                    Ok(()) => self.info(format!("Deleted {name}")),
                    Err(e) => self.error(e.to_string()),
                }
                self.refresh();
            }
            Which::Remote => {
                self.info(format!("Deleting {name} ..."));
                self.send(SftpCmd::Remove { path: join_remote(&self.remote.path, name), is_dir });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_paths() {
        assert_eq!(join_remote("/", "etc"), "/etc");
        assert_eq!(join_remote("/home/u", "f"), "/home/u/f");
        assert_eq!(remote_parent("/home/u"), "/home");
        assert_eq!(remote_parent("/home"), "/");
        assert_eq!(remote_parent("/"), "/");
        assert!(safe_name("notes.txt"));
        assert!(!safe_name(".."));
        assert!(!safe_name("a/b"));
        assert!(!safe_name("..\\x"));
        assert_eq!(human_size(1536), "1.5K");
    }

    fn entry(name: &str, is_dir: bool, size: u64, mtime: u64) -> Entry {
        Entry { name: name.into(), is_dir, is_link: false, size, mtime: Some(mtime) }
    }

    fn names(panel: &Panel) -> Vec<&str> {
        panel.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn panel_sorting_and_filtering() {
        let mut panel = Panel::default();
        let listing = vec![
            entry("notes.txt", false, 300, 10),
            entry("Zeta", true, 0, 5),
            entry(".profile", false, 20, 30),
            entry("big.iso", false, 9000, 20),
            entry("alpha", true, 0, 50),
        ];
        panel.set("/home/u".into(), listing.clone(), true);
        assert_eq!(names(&panel), ["..", "alpha", "Zeta", ".profile", "big.iso", "notes.txt"]);

        panel.set_sort(SortKey::Size);
        assert_eq!(names(&panel), ["..", "alpha", "Zeta", "big.iso", "notes.txt", ".profile"]);
        panel.set_sort(SortKey::Size); // again: smallest first, directories stay on top
        assert_eq!(names(&panel), ["..", "Zeta", "alpha", ".profile", "notes.txt", "big.iso"]);
        panel.set_sort(SortKey::Time);
        assert_eq!(names(&panel), ["..", "alpha", "Zeta", ".profile", "big.iso", "notes.txt"]);

        // The cursor follows the file it was on.
        panel.sel = 4;
        panel.cycle_sort(); // back to name
        assert_eq!(panel.selected().unwrap().name, "big.iso");

        panel.show_hidden = false;
        panel.refresh_view();
        assert_eq!(names(&panel), ["..", "alpha", "Zeta", "big.iso", "notes.txt"]);
        panel.filter = "T".into();
        panel.refresh_view();
        assert_eq!(names(&panel), ["..", "Zeta", "notes.txt"]);
        assert_eq!((panel.shown(), panel.total()), (2, 5));
        panel.filter = "*.iso".into();
        panel.refresh_view();
        assert_eq!(names(&panel), ["..", "big.iso"]);

        // A refresh of the same directory keeps the view settings; a new
        // directory drops the filter.
        panel.set("/home/u".into(), listing.clone(), true);
        assert_eq!(names(&panel), ["..", "big.iso"]);
        panel.set("/home".into(), listing, true);
        assert_eq!(panel.entries.len(), 5);

        assert!(name_matches("", "x") && name_matches("a?c*", "ABCdef") && name_matches("*", ""));
        assert!(!name_matches("a?c", "abcd") && !name_matches("*.txt", "a.txt.bak"));
        assert!(name_matches("*a*b", "xaxxbxab") && !name_matches("?", ""));
    }
}
