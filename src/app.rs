//! Application state and input handling.

use crate::config::{
    self, Auth, Backend, Config, ExportFile, Folder, Host, Node as CfgNode, Preset, PresetNode, Row, Tool,
    ToolPlace,
};
use crate::event::{AppEvent, Events, PromptKind, PromptReq};
use crate::keys;
use crate::layout::{self, Dir, Divider, Node, PaneId, Side};
use crate::session::{self, Found, Program, Selection, Session, Status, Target};
use crate::sftp::{Browser, SortKey, Which};
use crate::theme::{self, Theme};
use crate::vault::{self, Secret, Vault};
use anyhow::{Context, anyhow, bail};
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use zeroize::Zeroizing;

pub enum PaneKind {
    Term(Session),
    Files(Browser),
}

pub struct Tab {
    pub root: Node,
    pub focus: PaneId,
    pub zoomed: bool,
    /// Typed input goes to every terminal pane of the tab.
    pub sync: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Sidebar,
    Pane,
}

#[derive(Debug, Clone, Copy)]
pub enum Place {
    NewTab,
    Split(Dir),
    /// Reuse an existing (dead) pane.
    Replace(PaneId),
}

/// What to open for a host.
#[derive(Clone)]
pub enum What {
    Shell,
    Files,
    /// SFTP browser starting in this remote directory.
    FilesAt(String),
    Scp { upload: bool, remote: String, local: String },
}

/// A tab about to be opened: which session goes into which pane.
pub enum Plan {
    Pane { host: Option<Host>, files: bool },
    Split { dir: Dir, ratio: f32, a: Box<Plan>, b: Box<Plan> },
}

impl Plan {
    fn needs_vault(&self) -> bool {
        match self {
            Plan::Pane { host, .. } => host.as_ref().is_some_and(|h| h.has_secret),
            Plan::Split { a, b, .. } => a.needs_vault() || b.needs_vault(),
        }
    }

    /// The shape of `node`, whose leaves are indexes into `hosts`.
    fn from_layout(node: &Node, hosts: &[Host]) -> Plan {
        match node {
            Node::Leaf(i) => Plan::Pane { host: hosts.get(*i as usize).cloned(), files: false },
            Node::Split { dir, ratio, a, b } => Plan::Split {
                dir: *dir,
                ratio: *ratio,
                a: Box::new(Plan::from_layout(a, hosts)),
                b: Box::new(Plan::from_layout(b, hosts)),
            },
        }
    }
}

/// Where a saved tree node goes: into `parent` (root when empty), right
/// after child number `after` or at the end.
#[derive(Clone, PartialEq)]
pub struct Spot {
    pub parent: Vec<usize>,
    pub after: Option<usize>,
}

pub struct ExportJob {
    path: String,
    /// Only this subtree; `None` exports everything.
    selected: Option<Vec<usize>>,
    /// Include the stored passwords, encrypted with this password.
    password: Option<Zeroizing<String>>,
}

pub struct Sidebar {
    /// `false`: collapsed to a thin strip.
    pub visible: bool,
    pub sel: usize,
    pub scroll: usize,
    pub filter: String,
    pub filtering: bool,
}

// ---------------------------------------------------------------------------
// Modals
// ---------------------------------------------------------------------------

pub enum FieldKind {
    Text,
    Secret,
    Choice(Vec<String>),
}

pub struct Field {
    pub label: &'static str,
    pub value: String,
    pub kind: FieldKind,
    pub choice: usize,
}

impl Field {
    fn text(label: &'static str, value: impl Into<String>) -> Field {
        Field { label, value: value.into(), kind: FieldKind::Text, choice: 0 }
    }

    fn secret(label: &'static str, value: impl Into<String>) -> Field {
        Field { label, value: value.into(), kind: FieldKind::Secret, choice: 0 }
    }

    fn choice(label: &'static str, options: Vec<&str>, choice: usize) -> Field {
        Field::options(label, options.into_iter().map(String::from).collect(), choice)
    }

    fn options(label: &'static str, options: Vec<String>, choice: usize) -> Field {
        Field { label, value: String::new(), kind: FieldKind::Choice(options), choice }
    }

    fn cycle(&mut self, forward: bool) {
        if let FieldKind::Choice(options) = &self.kind {
            let n = options.len();
            self.choice = if forward { (self.choice + 1) % n } else { (self.choice + n - 1) % n };
        }
    }
}

impl Drop for Field {
    fn drop(&mut self) {
        if matches!(self.kind, FieldKind::Secret) {
            zeroize::Zeroize::zeroize(&mut self.value);
        }
    }
}

/// Work postponed until the vault has been unlocked or created.
pub enum Deferred {
    Open { host: Host, place: Place, what: What },
    SaveHost {
        host: Host,
        password: String,
        passphrase: String,
        edit: Option<Vec<usize>>,
        spot: Spot,
        loaded: bool,
    },
    EditHost(Vec<usize>),
    /// Open a whole tab (layout preset or grid).
    Plan(Plan),
    Export(ExportJob),
    Import { nodes: Vec<CfgNode>, secrets: HashMap<String, Secret>, name: String, note: String },
    /// Show the "change master password" form.
    VaultPassword,
    /// What to open once the vault question at startup is answered.
    Startup(String),
    /// Show the stored password of this connection (host id).
    Reveal(String),
    /// Start external program number `index` for a connection.
    Tool { index: usize, host: Option<Host> },
    Nothing,
}

pub enum FormKind {
    /// `parents[i]` is the folder behind option `i` of the "Folder" field.
    Host { edit: Option<Vec<usize>>, spot: Spot, parents: Vec<Vec<usize>>, base: Host, loaded: bool },
    Folder { edit: Option<Vec<usize>>, spot: Spot, parents: Vec<Vec<usize>> },
    PresetName { layout: PresetNode },
    RenamePreset { path: Vec<usize>, parents: Vec<Vec<usize>> },
    Export { selected: Option<Vec<usize>> },
    Import,
    VaultPassword,
    VaultUnlock { then: Deferred },
    VaultCreate { then: Deferred },
    Prompt { reply: Option<oneshot::Sender<Option<String>>> },
    Scp { host: Host },
    Mkdir { pane: PaneId },
    Goto { pane: PaneId, which: Which },
    Rename { pane: PaneId, from: String },
    /// An external program: a new one, or number `edit` changed.
    Tool { edit: Option<usize> },
    Settings,
}

pub struct Form {
    pub title: String,
    pub note: String,
    pub fields: Vec<Field>,
    pub focus: usize,
    pub error: String,
    pub kind: FormKind,
}

pub enum ConfirmAction {
    Quit,
    DeleteNode(Vec<usize>),
    ClosePane(PaneId),
    CloseTab(usize),
    DeleteFile { pane: PaneId, which: Which, name: String, is_dir: bool },
    HostKey { reply: Option<oneshot::Sender<Option<String>>> },
    /// Leave the theme editor without saving.
    DiscardTheme,
    DeleteTheme(String),
    /// A stored password is on show; "Copy" puts this on the clipboard.
    Secret(Zeroizing<String>),
    /// Offer to set a master password.
    SetMaster,
    DeleteTool(usize),
}

pub struct Confirm {
    pub title: String,
    pub text: String,
    /// (label, hotkey)
    pub buttons: Vec<(&'static str, char)>,
    pub sel: usize,
    pub action: ConfirmAction,
}

impl Drop for Confirm {
    fn drop(&mut self) {
        if matches!(self.action, ConfirmAction::Secret(_)) {
            zeroize::Zeroize::zeroize(&mut self.text);
        }
    }
}

/// Who executes the key a context-menu entry stands for.
#[derive(Clone)]
pub enum MenuTarget {
    Sidebar,
    Files(PaneId),
    /// A prefix-key command.
    Prefix,
    /// The external programs, to start one for this connection: entry
    /// number `n` is program number `n`, the one after them adds a program.
    Tools(Option<Box<Host>>),
    /// The colour themes: entry number `n` is theme number `n` of
    /// `theme::all_names`, the one after them makes a new theme.
    Themes,
}

/// A context menu; every entry is a shortcut for an existing key.
pub struct Menu {
    pub title: String,
    pub items: Vec<(String, KeyCode)>,
    pub sel: usize,
    /// Screen position of the click that opened it.
    pub at: (u16, u16),
    pub target: MenuTarget,
    /// Keys that work in this menu besides choosing, shown under it.
    pub hint: &'static str,
}

pub enum Modal {
    Form(Form),
    Confirm(Confirm),
    Menu(Menu),
    Theme(ThemeEditor),
    Help,
}

/// The theme editor: a theme of the user's own being made or changed. While
/// it is open the whole screen is drawn in its colours.
pub struct ThemeEditor {
    pub name: String,
    /// The theme this changes (its name); `None` makes a new one.
    pub original: Option<String>,
    /// The built-in theme it started from.
    pub base: String,
    pub theme: Theme,
    /// As it was when the editor opened.
    before: (String, Theme),
    /// The selected part (see `theme::PARTS`), and the first one shown.
    pub sel: usize,
    pub scroll: usize,
    /// What is being typed: a colour for the selected part, or the name.
    pub input: Option<(EditorInput, String)>,
    pub error: String,
    copied: Option<ratatui::style::Color>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EditorInput {
    Color,
    Name,
}

impl ThemeEditor {
    pub fn changed(&self) -> bool {
        self.before != (self.name.clone(), self.theme)
    }

    /// The theme a new one was copied from.
    pub fn before_name(&self) -> &str {
        self.before.0.strip_suffix(" copy").unwrap_or(&self.base)
    }
}

// ---------------------------------------------------------------------------
// Geometry remembered from the last frame, for mouse hit-testing
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Geom {
    pub tabs: Vec<(Rect, usize)>,
    pub new_tab: Rect,
    pub sidebar: Rect,
    pub sidebar_list: Rect,
    /// The search line on top of the connection list.
    pub sidebar_search: Rect,
    /// The rows of the theme editor, with the number of the part each shows.
    pub theme_rows: Vec<(Rect, usize)>,
    /// Collapse button of the sidebar, or the whole strip when collapsed.
    pub sidebar_toggle: Rect,
    /// Clickable column headers of the file browser.
    pub file_headers: Vec<(PaneId, Which, SortKey, Rect)>,
    /// Title bars (the path) of the file browser's two sides.
    pub file_titles: Vec<(PaneId, Which, Rect)>,
    pub menu_items: Vec<(Rect, usize)>,
    pub workspace: Rect,
    /// (pane, outer rect, inner rect)
    pub panes: Vec<(PaneId, Rect, Rect)>,
    pub dividers: Vec<Divider>,
    /// File-browser list areas.
    pub files: Vec<(PaneId, Which, Rect)>,
    pub modal: Rect,
    pub fields: Vec<(Rect, usize)>,
    pub buttons: Vec<(Rect, usize)>,
}

enum Drag {
    Divider { path: Vec<bool>, dir: Dir, area: Rect },
    Sidebar,
    Select { pane: PaneId },
    Forward { pane: PaneId },
}

pub struct App {
    pub config: Config,
    pub vault: Vault,
    pub panes: HashMap<PaneId, PaneKind>,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    pub focus: Focus,
    pub sidebar: Sidebar,
    pub modals: Vec<Modal>,
    pub prefix_armed: bool,
    pub mouse: bool,
    pub should_quit: bool,
    pub geom: Geom,
    pub status: Option<(String, Instant)>,
    /// Text waiting to be pushed to the system clipboard (OSC 52).
    pub clipboard: Option<String>,
    /// Built-in clipboard: read and write the operating system's clipboard
    /// directly. Off: copies are only handed to the terminal (OSC 52).
    pub system_clipboard: bool,
    /// The last selection copied inside Alis: what a right-click pastes
    /// when the system clipboard cannot be reached.
    pub last_copy: String,
    pub help_scroll: usize,
    /// The colours everything is drawn in (from the settings).
    pub theme: Theme,
    clip: Option<arboard::Clipboard>,
    /// Running inside WSL: Windows' clipboard is reachable when nothing else is.
    wsl: bool,
    /// Set when mouse capture must be re-applied to the real terminal.
    pub mouse_dirty: bool,
    rt: tokio::runtime::Handle,
    events: Events,
    next_id: PaneId,
    drag: Option<Drag>,
    last_click: Option<(Instant, u16, u16)>,
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        } else if !c.is_control() {
            out.push(c);
        } else if c == '\n' {
            out.push(' ');
        }
    }
    out
}

fn hit(rect: Rect, x: u16, y: u16) -> bool {
    rect.contains(Position::new(x, y))
}

impl App {
    pub fn new(config: Config, vault: Vault, rt: tokio::runtime::Handle, events: Events) -> App {
        let mouse = config.settings.mouse;
        let system_clipboard = config.settings.clipboard;
        let (theme, _) = Theme::resolve(&config.settings.theme, &config.themes, &config.settings.colors);
        App {
            config,
            vault,
            panes: HashMap::new(),
            tabs: Vec::new(),
            active_tab: 0,
            focus: Focus::Sidebar,
            sidebar: Sidebar { visible: true, sel: 0, scroll: 0, filter: String::new(), filtering: false },
            modals: Vec::new(),
            prefix_armed: false,
            mouse,
            should_quit: false,
            geom: Geom::default(),
            status: None,
            clipboard: None,
            system_clipboard,
            last_copy: String::new(),
            help_scroll: 0,
            theme,
            clip: None,
            wsl: crate::clip::in_wsl(),
            mouse_dirty: false,
            rt,
            events,
            next_id: 1,
            drag: None,
            last_click: None,
        }
    }

    pub fn notify(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), Instant::now()));
    }

    fn save_config(&mut self) {
        if let Err(e) = self.config.save() {
            self.notify(format!("Cannot save config: {e:#}"));
        }
    }

    pub fn tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active_tab)
    }

    pub fn focused_pane(&self) -> Option<PaneId> {
        self.tab().map(|t| t.focus)
    }

    fn focused_term(&mut self) -> Option<&mut Session> {
        let id = self.focused_pane()?;
        match self.panes.get_mut(&id)? {
            PaneKind::Term(s) => Some(s),
            PaneKind::Files(_) => None,
        }
    }

    fn browser(&mut self, pane: PaneId) -> Option<&mut Browser> {
        match self.panes.get_mut(&pane)? {
            PaneKind::Files(b) => Some(b),
            PaneKind::Term(_) => None,
        }
    }

    pub fn pane_label(&self, id: PaneId) -> String {
        match self.panes.get(&id) {
            Some(PaneKind::Term(s)) => s.label(),
            Some(PaneKind::Files(b)) => format!("sftp {}", b.host.name),
            None => String::new(),
        }
    }

    /// Is there a live session to this host? (sidebar indicator)
    pub fn host_active(&self, id: &str) -> bool {
        self.panes.values().any(|p| match p {
            PaneKind::Term(s) => {
                s.is_alive() && matches!(&s.target, Target::Ssh(h) if h.id == id)
            }
            PaneKind::Files(b) => b.host.id == id && !matches!(b.status, Status::Closed(_)),
        })
    }

    fn alive_count(&self) -> usize {
        self.panes
            .values()
            .filter(|p| match p {
                PaneKind::Term(s) => s.is_alive(),
                PaneKind::Files(b) => !matches!(b.status, Status::Closed(_)),
            })
            .count()
    }

    // -----------------------------------------------------------------------
    // Background events
    // -----------------------------------------------------------------------

    pub fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Input(Event::Key(key)) => {
                if key.kind != KeyEventKind::Release {
                    self.on_key(keys::normalize(key));
                }
            }
            AppEvent::Input(Event::Mouse(m)) => self.on_mouse(m),
            AppEvent::Input(Event::Paste(text)) => self.on_paste(&text),
            AppEvent::Input(_) => {}
            AppEvent::Output(pane, data) => match self.panes.get_mut(&pane) {
                Some(PaneKind::Term(s)) => {
                    s.feed(&data);
                    // A program in the pane (tmux, vim ...) copied something.
                    if let Some(text) = s.copied.take() {
                        self.copy(text);
                    }
                }
                Some(PaneKind::Files(b)) => {
                    let text = strip_ansi(&String::from_utf8_lossy(&data));
                    let text = text.trim();
                    if !text.is_empty() {
                        b.info(text);
                    }
                }
                None => {}
            },
            AppEvent::Paste(text) => self.paste_text(text),
            AppEvent::Hangup => self.should_quit = true,
            AppEvent::Connected(pane) => {
                if let Some(PaneKind::Term(s)) = self.panes.get_mut(&pane) {
                    s.status = Status::Connected;
                }
            }
            AppEvent::Closed(pane, error) => match self.panes.get_mut(&pane) {
                Some(PaneKind::Term(s)) => s.mark_closed(error),
                Some(PaneKind::Files(b)) => b.closed(error),
                None => {}
            },
            AppEvent::Prompt(pane, req) => self.on_prompt(pane, req),
            AppEvent::Sftp(pane, ev) => {
                if let Some(b) = self.browser(pane) {
                    b.on_event(ev);
                }
            }
        }
    }

    fn on_prompt(&mut self, pane: PaneId, req: PromptReq) {
        if !self.panes.contains_key(&pane) {
            return; // pane already closed; dropping the request cancels it
        }
        let title = format!("{} — {}", req.title, self.pane_label(pane));
        let modal = match req.kind {
            PromptKind::HostKey => Modal::Confirm(Confirm {
                title,
                text: req.message,
                buttons: vec![("Yes, remember", 'y'), ("Once", 'o'), ("No", 'n')],
                sel: 2,
                action: ConfirmAction::HostKey { reply: Some(req.reply) },
            }),
            PromptKind::Secret | PromptKind::Text => {
                let field = if req.kind == PromptKind::Secret {
                    Field::secret("Answer", "")
                } else {
                    Field::text("Answer", "")
                };
                Modal::Form(Form {
                    title,
                    note: req.message,
                    fields: vec![field],
                    focus: 0,
                    error: String::new(),
                    kind: FormKind::Prompt { reply: Some(req.reply) },
                })
            }
        };
        // Do not steal focus from a dialog the user is already typing into.
        if self.modals.is_empty() {
            self.modals.push(modal);
        } else {
            self.modals.insert(0, modal);
        }
    }

    // -----------------------------------------------------------------------
    // Panes and tabs
    // -----------------------------------------------------------------------

    fn guess_size(&self) -> (u16, u16) {
        let w = self.geom.workspace;
        if w.width > 4 && w.height > 4 { (w.height - 2, w.width - 2) } else { (24, 80) }
    }

    fn place_pane(&mut self, id: PaneId, kind: PaneKind, place: Place) {
        self.panes.insert(id, kind);
        match place {
            Place::Replace(_) => {}
            Place::Split(dir) if self.tab().is_some() => {
                let tab = &mut self.tabs[self.active_tab];
                tab.root.split(tab.focus, id, dir);
                tab.focus = id;
                tab.zoomed = false;
            }
            _ => {
                self.tabs.push(Tab { root: Node::Leaf(id), focus: id, zoomed: false, sync: false });
                self.active_tab = self.tabs.len() - 1;
            }
        }
        self.focus = Focus::Pane;
    }

    fn alloc_id(&mut self, place: Place) -> PaneId {
        if let Place::Replace(id) = place {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn open_local(&mut self, place: Place) {
        let id = self.alloc_id(place);
        let (rows, cols) = self.guess_size();
        let s = Session::local_shell(id, rows, cols, &self.config.settings, self.events.clone());
        self.place_pane(id, PaneKind::Term(s), place);
    }

    /// Open a shell / file browser / scp run for a host, unlocking the vault
    /// first when it holds a secret for it.
    pub fn open_host(&mut self, host: Host, place: Place, what: What) {
        if host.has_secret && self.vault.exists() && !self.vault.is_unlocked() {
            self.ask_unlock(Deferred::Open { host, place, what });
        } else {
            self.open_host_now(host, place, what);
        }
    }

    fn make_pane(&self, id: PaneId, host: &Host, what: What) -> PaneKind {
        let (rows, cols) = self.guess_size();
        let secret = self.vault.get(&host.id).cloned();
        let settings = &self.config.settings;
        let events = self.events.clone();
        match what {
            What::Shell => PaneKind::Term(session::open_ssh(
                id,
                host,
                secret.as_ref(),
                rows,
                cols,
                settings,
                &self.rt,
                events,
            )),
            What::Files => {
                let creds = session::to_creds(host, secret.as_ref());
                PaneKind::Files(Browser::open(id, creds, &self.rt, events, None))
            }
            What::FilesAt(dir) => {
                let creds = session::to_creds(host, secret.as_ref());
                PaneKind::Files(Browser::open(id, creds, &self.rt, events, Some(dir)))
            }
            What::Scp { upload, remote, local } => {
                let cmd = session::scp_command(host, settings, upload, &remote, &local);
                PaneKind::Term(Session::system(
                    id,
                    Target::Tool(host.clone()),
                    cmd,
                    secret.as_ref(),
                    rows,
                    cols,
                    settings,
                    events,
                ))
            }
        }
    }

    fn open_host_now(&mut self, host: Host, place: Place, what: What) {
        let id = self.alloc_id(place);
        let kind = self.make_pane(id, &host, what);
        self.place_pane(id, kind, place);
    }

    /// Split the focused pane, opening another session to the same target.
    fn split_focused(&mut self, dir: Dir) {
        let Some(id) = self.focused_pane() else {
            return self.open_local(Place::NewTab);
        };
        let target = match self.panes.get(&id) {
            Some(PaneKind::Term(s)) => s.target.clone(),
            Some(PaneKind::Files(b)) => Target::Ssh(b.host.clone()),
            None => Target::Local,
        };
        match target.host().cloned() {
            None => self.open_local(Place::Split(dir)),
            Some(h) => {
                // Prefer the current definition of the host if it still exists.
                let host = self.config.find_host(&h.id).cloned().unwrap_or(h);
                self.open_host(host, Place::Split(dir), What::Shell);
            }
        }
    }

    fn reconnect(&mut self, id: PaneId) {
        let target = match self.panes.get(&id) {
            Some(PaneKind::Term(s)) if !s.is_alive() => s.target.clone(),
            Some(PaneKind::Files(b)) if matches!(b.status, Status::Closed(_)) => {
                let host = b.host.clone();
                return self.open_host(host, Place::Replace(id), What::Files);
            }
            _ => return,
        };
        match target {
            Target::Local => self.open_local(Place::Replace(id)),
            Target::Ssh(h) => {
                let host = self.config.find_host(&h.id).cloned().unwrap_or(h);
                self.open_host(host, Place::Replace(id), What::Shell);
            }
            Target::Tool(_) => {}
            // Run the program again.
            Target::Program(program) => self.open_program(program, Place::Replace(id)),
        }
    }

    pub fn close_pane(&mut self, id: PaneId) {
        self.panes.remove(&id);
        let Some(ti) = self.tabs.iter().position(|t| t.root.contains(id)) else { return };
        let tab = &mut self.tabs[ti];
        if tab.root.remove(id) {
            if tab.focus == id {
                tab.focus = tab.root.panes().first().copied().unwrap_or(id);
            }
            tab.zoomed = false;
        } else {
            self.tabs.remove(ti);
            if self.active_tab > ti || self.active_tab >= self.tabs.len() {
                self.active_tab = self.active_tab.saturating_sub(1);
            }
        }
        if self.tabs.is_empty() {
            self.focus = Focus::Sidebar;
            self.sidebar.visible = true;
        }
    }

    fn close_tab(&mut self, index: usize) {
        if let Some(tab) = self.tabs.get(index) {
            for id in tab.root.panes() {
                self.close_pane(id);
            }
        }
    }

    fn request_close_pane(&mut self, id: PaneId) {
        let alive = match self.panes.get(&id) {
            Some(PaneKind::Term(s)) => s.is_alive(),
            Some(PaneKind::Files(b)) => b.busy,
            None => return,
        };
        if alive {
            let text = format!("Close '{}'? The session is still active.", self.pane_label(id));
            self.confirm("Close pane", text, ConfirmAction::ClosePane(id));
        } else {
            self.close_pane(id);
        }
    }

    fn move_focus(&mut self, side: Side) {
        let rects: Vec<(PaneId, Rect)> = self.geom.panes.iter().map(|(id, r, _)| (*id, *r)).collect();
        let Some(tab) = self.tabs.get_mut(self.active_tab) else { return };
        if let Some(next) = layout::neighbor(&rects, tab.focus, side) {
            tab.focus = next;
            self.focus = Focus::Pane;
        } else if side == Side::Left && self.sidebar.visible {
            self.focus = Focus::Sidebar;
        }
    }

    fn select_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active_tab = index;
            self.focus = Focus::Pane;
        }
    }

    // -----------------------------------------------------------------------
    // Modals
    // -----------------------------------------------------------------------

    fn confirm(&mut self, title: &str, text: String, action: ConfirmAction) {
        self.modals.push(Modal::Confirm(Confirm {
            title: title.to_string(),
            text,
            buttons: vec![("Yes", 'y'), ("No", 'n')],
            sel: 1,
            action,
        }));
    }

    fn form(&mut self, title: &str, note: &str, fields: Vec<Field>, kind: FormKind) {
        self.modals.push(Modal::Form(Form {
            title: title.to_string(),
            note: note.to_string(),
            fields,
            focus: 0,
            error: String::new(),
            kind,
        }));
    }

    fn ask_unlock(&mut self, then: Deferred) {
        self.form(
            "Unlock password vault",
            "Enter the master password. Esc continues without stored passwords.",
            vec![Field::secret("Master password", "")],
            FormKind::VaultUnlock { then },
        );
    }

    fn ask_create_vault(&mut self, then: Deferred) {
        self.form(
            "Create password vault",
            "Passwords are stored encrypted (Argon2id + XChaCha20-Poly1305).\n\
             Choose a master password; it cannot be recovered if lost.\n\
             Or leave both fields empty for NO master password: Alis then never asks, \
             and the key is kept in vault.key, readable only by your user account.",
            vec![Field::secret("Master password", ""), Field::secret("Repeat", "")],
            FormKind::VaultCreate { then },
        );
    }

    fn run_deferred(&mut self, then: Deferred, unlocked: bool) {
        match then {
            Deferred::Open { host, place, what } => self.open_host_now(host, place, what),
            Deferred::SaveHost { host, password, passphrase, edit, spot, loaded } => {
                if unlocked {
                    self.save_host(host, password, passphrase, edit, spot, loaded);
                } else {
                    self.save_host(host, String::new(), String::new(), edit, spot, false);
                    self.notify("Host saved WITHOUT the password (vault not unlocked)");
                }
            }
            Deferred::EditHost(path) => self.host_form(Some(path)),
            Deferred::Plan(plan) => self.open_plan_now(plan),
            Deferred::Export(job) => {
                if unlocked {
                    self.export_now(job);
                } else {
                    self.notify("Export cancelled: the vault was not unlocked");
                }
            }
            Deferred::Import { nodes, secrets, name, note } => self.import_now(nodes, secrets, name, note),
            Deferred::VaultPassword => {
                if unlocked {
                    self.vault_password();
                }
            }
            Deferred::Startup(name) => {
                if !name.is_empty() {
                    self.open_named(&name);
                }
            }
            Deferred::Reveal(id) => {
                if unlocked {
                    self.reveal(&id);
                }
            }
            Deferred::Tool { index, host } => {
                if unlocked {
                    self.run_tool(index, host);
                }
            }
            Deferred::Nothing => {}
        }
    }

    /// The "Folder" choice of the host / folder forms: every place a node
    /// can live in. `moving` is the node being edited, which cannot be put
    /// into itself.
    fn location_field(&self, current: &[usize], moving: Option<&[usize]>) -> (Field, Vec<Vec<usize>>) {
        let mut labels = vec!["(top level)".to_string()];
        let mut parents = vec![Vec::new()];
        for (path, label) in self.config.folders() {
            if moving.is_some_and(|m| path.starts_with(m)) {
                continue;
            }
            labels.push(label);
            parents.push(path);
        }
        let choice = parents.iter().position(|p| p.as_slice() == current).unwrap_or(0);
        (Field::options("Folder", labels, choice), parents)
    }

    /// Spot for a new node (next to / inside the selected row) or, when
    /// editing, the place the node is in now.
    fn spot_for(&self, edit: Option<&[usize]>, inside: bool) -> Spot {
        match edit {
            Some(path) => Spot { parent: path[..path.len().saturating_sub(1)].to_vec(), after: None },
            None => {
                let selected = self.selected_row().map(|r| r.path);
                let (parent, after) = self.config.spot(selected.as_deref(), inside);
                Spot { parent, after }
            }
        }
    }

    /// The spot the form asks for: the original one unless the user picked
    /// another folder.
    fn chosen_spot(spot: &Spot, parents: &[Vec<usize>], choice: usize) -> Spot {
        match parents.get(choice) {
            Some(parent) if *parent != spot.parent => Spot { parent: parent.clone(), after: None },
            _ => spot.clone(),
        }
    }

    /// Move an edited node when another folder was chosen for it.
    fn relocate(&mut self, path: Vec<usize>, parent: &[usize]) -> Vec<usize> {
        if path.is_empty() || path[..path.len() - 1] == *parent {
            return path;
        }
        self.config.move_into(&path, parent).unwrap_or(path)
    }

    /// Make a row visible (unfold its ancestors, drop the filter) and select it.
    fn show_path(&mut self, path: &[usize]) {
        for depth in 1..path.len() {
            if let Some(CfgNode::Folder(f)) = self.config.node_mut(&path[..depth]) {
                f.expanded = true;
            }
        }
        self.sidebar.filter.clear();
        self.sidebar.filtering = false;
        self.select_path(path);
    }

    fn folder_form(&mut self, edit: Option<Vec<usize>>) {
        let name = match &edit {
            Some(path) => match self.config.node(path) {
                Some(CfgNode::Folder(f)) => f.name.clone(),
                _ => return,
            },
            None => String::new(),
        };
        // A new folder becomes a sibling of the selected row: creating it
        // inside a selected folder would make a second top-level folder
        // impossible. The "Folder" field nests it when that is wanted.
        let spot = self.spot_for(edit.as_deref(), false);
        let (location, parents) = self.location_field(&spot.parent, edit.as_deref());
        let title = if edit.is_some() { "Edit folder" } else { "New folder" };
        self.form(
            title,
            "Folder: where it lives (Space or \u{2190}/\u{2192} changes it).",
            vec![Field::text("Name", name), location],
            FormKind::Folder { edit, spot, parents },
        );
    }

    fn host_form(&mut self, edit: Option<Vec<usize>>) {
        let spot = self.spot_for(edit.as_deref(), true);
        let (location, parents) = self.location_field(&spot.parent, None);
        let base = match &edit {
            Some(path) => match self.config.node(path) {
                Some(CfgNode::Host(h)) => h.clone(),
                _ => return,
            },
            None => Host {
                id: config::new_id(),
                name: String::new(),
                host: String::new(),
                port: 22,
                user: String::new(),
                backend: Backend::Native,
                auth: Auth::Password,
                key_path: String::new(),
                extra_args: String::new(),
                description: String::new(),
                has_secret: false,
            },
        };
        let mut secret = Secret::default();
        let mut loaded = true;
        if base.has_secret {
            match self.vault.get(&base.id) {
                Some(s) if self.vault.is_unlocked() => secret = s.clone(),
                _ => loaded = self.vault.is_unlocked(),
            }
        }
        let note = if loaded {
            "Tab/arrows: move   Space/←→: change option   Enter: save   Esc: cancel"
        } else {
            "Vault is locked: leave the password fields empty to keep the stored values.\n\
             Tab/arrows: move   Space/←→: change option   Enter: save   Esc: cancel"
        };
        let fields = vec![
            Field::text("Name", base.name.clone()),
            Field::text("Host / IP", base.host.clone()),
            Field::text("Port", base.port.to_string()),
            Field::text("User", base.user.clone()),
            Field::choice(
                "Client",
                vec!["built-in (native)", "system ssh binary"],
                (base.backend == Backend::System) as usize,
            ),
            Field::choice(
                "Auth",
                vec!["password", "key file", "ssh-agent"],
                match base.auth {
                    Auth::Password => 0,
                    Auth::Key => 1,
                    Auth::Agent => 2,
                },
            ),
            Field::text("Key file", base.key_path.clone()),
            Field::secret("Password", secret.password.clone()),
            Field::secret("Key passphrase", secret.passphrase.clone()),
            Field::text("Extra ssh args", base.extra_args.clone()),
            Field::text("Description", base.description.clone()),
            location,
        ];
        let title = if edit.is_some() { "Edit connection" } else { "New connection" };
        self.form(title, note, fields, FormKind::Host { edit, spot, parents, base, loaded });
    }

    fn edit_selected(&mut self) {
        let Some(row) = self.selected_row() else { return };
        if row.is_folder {
            return self.folder_form(Some(row.path));
        }
        if row.is_preset {
            let spot = self.spot_for(Some(&row.path), false);
            let (location, parents) = self.location_field(&spot.parent, None);
            self.form(
                "Edit layout preset",
                "To change the panes: open the preset, rearrange, and save it again under the same name.",
                vec![Field::text("Name", row.name), location],
                FormKind::RenamePreset { path: row.path, parents },
            );
            return;
        }
        let locked = self.vault.exists() && !self.vault.is_unlocked();
        match self.config.node(&row.path) {
            Some(CfgNode::Host(h)) if h.has_secret && locked => {
                self.ask_unlock(Deferred::EditHost(row.path));
            }
            _ => self.host_form(Some(row.path)),
        }
    }

    fn save_host(
        &mut self,
        mut host: Host,
        password: String,
        passphrase: String,
        edit: Option<Vec<usize>>,
        spot: Spot,
        loaded: bool,
    ) {
        if password.is_empty() && passphrase.is_empty() {
            if loaded && self.vault.is_unlocked() {
                if let Err(e) = self.vault.remove(&host.id) {
                    self.notify(format!("Vault error: {e:#}"));
                }
                host.has_secret = false;
            }
        } else {
            if !self.vault.is_unlocked() {
                let then = Deferred::SaveHost { host, password, passphrase, edit, spot, loaded };
                if self.vault.exists() {
                    self.ask_unlock(then);
                } else {
                    self.ask_create_vault(then);
                }
                return;
            }
            let mut secret = if loaded {
                Secret::default()
            } else {
                self.vault.get(&host.id).cloned().unwrap_or_default()
            };
            if loaded || !password.is_empty() {
                secret.password = password;
            }
            if loaded || !passphrase.is_empty() {
                secret.passphrase = passphrase;
            }
            match self.vault.set(&host.id, secret) {
                Ok(()) => host.has_secret = true,
                Err(e) => self.notify(format!("Vault error: {e:#}")),
            }
        }
        let path = match edit {
            Some(path) => {
                if let Some(node) = self.config.node_mut(&path) {
                    *node = CfgNode::Host(host);
                }
                self.relocate(path, &spot.parent)
            }
            None => self.config.insert_in(&spot.parent, spot.after, CfgNode::Host(host)),
        };
        self.save_config();
        self.show_path(&path);
    }

    /// Returns the form back (with an error set) when validation fails.
    fn submit_form(&mut self, mut form: Form) -> Option<Form> {
        let value = |form: &Form, i: usize| form.fields[i].value.trim().to_string();
        match std::mem::replace(&mut form.kind, FormKind::Settings) {
            FormKind::Host { edit, spot, parents, base, loaded } => {
                let mut host = base.clone();
                host.host = value(&form, 1);
                host.name = value(&form, 0);
                if host.name.is_empty() {
                    host.name = host.host.clone();
                }
                host.user = value(&form, 3);
                let port = value(&form, 2).parse::<u16>().ok().filter(|p| *p > 0);
                let error = if host.host.is_empty() {
                    "Host / IP is required"
                } else if port.is_none() {
                    "Port must be a number between 1 and 65535"
                } else {
                    ""
                };
                if !error.is_empty() {
                    form.error = error.into();
                    form.kind = FormKind::Host { edit, spot, parents, base, loaded };
                    return Some(form);
                }
                host.port = port.unwrap_or(22);
                host.backend = if form.fields[4].choice == 1 { Backend::System } else { Backend::Native };
                host.auth = match form.fields[5].choice {
                    1 => Auth::Key,
                    2 => Auth::Agent,
                    _ => Auth::Password,
                };
                host.key_path = value(&form, 6);
                host.extra_args = value(&form, 9);
                host.description = value(&form, 10);
                let password = form.fields[7].value.clone();
                let passphrase = form.fields[8].value.clone();
                let spot = App::chosen_spot(&spot, &parents, form.fields[11].choice);
                self.save_host(host, password, passphrase, edit, spot, loaded);
            }
            FormKind::Folder { edit, spot, parents } => {
                let name = value(&form, 0);
                if name.is_empty() {
                    form.error = "Name is required".into();
                    form.kind = FormKind::Folder { edit, spot, parents };
                    return Some(form);
                }
                let spot = App::chosen_spot(&spot, &parents, form.fields[1].choice);
                let path = match edit {
                    Some(path) => {
                        if let Some(CfgNode::Folder(f)) = self.config.node_mut(&path) {
                            f.name = name;
                        }
                        self.relocate(path, &spot.parent)
                    }
                    None => self.config.insert_in(
                        &spot.parent,
                        spot.after,
                        CfgNode::Folder(Folder { name, expanded: true, children: Vec::new() }),
                    ),
                };
                self.save_config();
                self.show_path(&path);
            }
            FormKind::PresetName { layout } => {
                let name = value(&form, 0);
                if name.is_empty() {
                    form.error = "Name is required".into();
                    form.kind = FormKind::PresetName { layout };
                    return Some(form);
                }
                let existing = self.config.find_path(&|n| {
                    matches!(n, CfgNode::Preset(p) if p.name.eq_ignore_ascii_case(&name))
                });
                let preset = CfgNode::Preset(Preset { name: name.clone(), layout });
                let path = match existing {
                    Some(path) => {
                        if let Some(slot) = self.config.node_mut(&path) {
                            *slot = preset;
                        }
                        path
                    }
                    None => self.config.insert_in(&[], None, preset),
                };
                self.save_config();
                self.show_path(&path);
                self.notify(format!("Saved layout preset '{name}': Enter on it in the sidebar opens it"));
            }
            FormKind::RenamePreset { path, parents } => {
                let name = value(&form, 0);
                if name.is_empty() {
                    form.error = "Name is required".into();
                    form.kind = FormKind::RenamePreset { path, parents };
                    return Some(form);
                }
                if let Some(CfgNode::Preset(p)) = self.config.node_mut(&path) {
                    p.name = name;
                }
                let parent = parents.get(form.fields[1].choice).cloned().unwrap_or_default();
                let path = self.relocate(path, &parent);
                self.save_config();
                self.show_path(&path);
            }
            FormKind::Export { selected } => {
                let path = value(&form, 0);
                let include = form.fields[2].choice == 1;
                let error = if path.is_empty() {
                    "File is required"
                } else if include && form.fields[3].value.is_empty() {
                    "Choose a file password: it protects the exported passwords"
                } else if include && form.fields[3].value != form.fields[4].value {
                    "Passwords do not match"
                } else {
                    ""
                };
                if !error.is_empty() {
                    form.error = error.into();
                    form.kind = FormKind::Export { selected };
                    return Some(form);
                }
                let job = ExportJob {
                    path,
                    selected: selected.filter(|_| form.fields[1].choice == 1),
                    password: include.then(|| Zeroizing::new(form.fields[3].value.clone())),
                };
                if include && self.vault.exists() && !self.vault.is_unlocked() {
                    self.ask_unlock(Deferred::Export(job));
                } else {
                    self.export_now(job);
                }
            }
            FormKind::Import => {
                let source = form.fields[0].choice;
                let file = value(&form, 1);
                let password = Zeroizing::new(form.fields[2].value.clone());
                if let Err(e) = self.read_import(source, &file, &password) {
                    form.error = format!("{e:#}");
                    form.kind = FormKind::Import;
                    return Some(form);
                }
            }
            FormKind::VaultPassword => {
                let error = if form.fields[0].value != form.fields[1].value {
                    "Passwords do not match".to_string()
                } else {
                    match self.vault.rekey(&form.fields[0].value) {
                        Ok(()) => String::new(),
                        Err(e) => format!("{e:#}"),
                    }
                };
                if !error.is_empty() {
                    form.error = error;
                    form.kind = FormKind::VaultPassword;
                    return Some(form);
                }
                self.notify(if self.vault.is_keyfile() {
                    "Master password removed: the vault now opens without asking"
                } else {
                    "Master password changed"
                });
            }
            FormKind::VaultUnlock { then } => match self.vault.unlock(&form.fields[0].value) {
                Ok(()) => self.run_deferred(then, true),
                Err(e) => {
                    form.error = format!("{e:#}");
                    form.fields[0].value.clear();
                    form.kind = FormKind::VaultUnlock { then };
                    return Some(form);
                }
            },
            FormKind::VaultCreate { then } => {
                let error = if form.fields[0].value != form.fields[1].value {
                    "Passwords do not match".to_string()
                } else {
                    match self.vault.create(&form.fields[0].value) {
                        Ok(()) => String::new(),
                        Err(e) => format!("{e:#}"),
                    }
                };
                if !error.is_empty() {
                    form.error = error;
                    form.kind = FormKind::VaultCreate { then };
                    return Some(form);
                }
                self.run_deferred(then, true);
            }
            FormKind::Prompt { reply } => {
                if let Some(reply) = reply {
                    let _ = reply.send(Some(form.fields[0].value.clone()));
                }
            }
            FormKind::Scp { host } => {
                let (remote, local) = (value(&form, 1), value(&form, 2));
                if remote.is_empty() || local.is_empty() {
                    form.error = "Both paths are required".into();
                    form.kind = FormKind::Scp { host };
                    return Some(form);
                }
                let upload = form.fields[0].choice == 1;
                self.open_host(host, Place::NewTab, What::Scp { upload, remote, local });
            }
            FormKind::Mkdir { pane } => {
                let name = value(&form, 0);
                if let Some(b) = self.browser(pane) {
                    b.mkdir(&name);
                }
            }
            FormKind::Goto { pane, which } => {
                let path = value(&form, 0);
                if let Some(b) = self.browser(pane) {
                    b.goto(which, &path);
                }
            }
            FormKind::Rename { pane, from } => {
                let to = value(&form, 0);
                if let Some(b) = self.browser(pane) {
                    b.rename(&from, &to);
                }
            }
            FormKind::Tool { edit } => {
                let (name, command) = (value(&form, 0), value(&form, 1));
                if name.is_empty() || command.is_empty() {
                    form.error = "Name and command are both required".into();
                    form.kind = FormKind::Tool { edit };
                    return Some(form);
                }
                let place = match form.fields[2].choice {
                    1 => ToolPlace::Split,
                    2 => ToolPlace::Window,
                    _ => ToolPlace::Tab,
                };
                let tool = Tool { name: name.clone(), command, place };
                match edit.and_then(|i| self.config.tools.get_mut(i)) {
                    Some(slot) => *slot = tool,
                    None => self.config.tools.push(tool),
                }
                self.save_config();
                self.notify(format!("Program '{name}' saved"));
            }
            FormKind::Settings => {
                let s = &mut self.config.settings;
                let prefix = value(&form, 0).to_lowercase();
                let scrollback = value(&form, 4).parse::<usize>();
                let passthrough = value(&form, 7).to_lowercase();
                let startup = value(&form, 8);
                let ok_prefix = prefix.strip_prefix("ctrl-").is_some_and(|r| {
                    r.len() == 1 && r.chars().all(|c| c.is_ascii_lowercase())
                });
                let error = if !ok_prefix {
                    "Prefix must look like ctrl-b"
                } else if scrollback.is_err() {
                    "Scrollback must be a number"
                } else if keys::parse_fkey(&passthrough).is_none() {
                    "Pass-through key must be one of f1 ... f12"
                } else {
                    ""
                };
                if !error.is_empty() {
                    form.error = error.into();
                    return Some(form);
                }
                s.prefix = prefix;
                s.ssh_binary = value(&form, 1);
                s.scp_binary = value(&form, 2);
                s.shell = value(&form, 3);
                s.scrollback = scrollback.unwrap_or(5000);
                s.autofill = form.fields[5].choice == 0;
                s.mouse = form.fields[6].choice == 0;
                s.passthrough_key = passthrough;
                s.startup = startup;
                s.clipboard = form.fields[9].choice == 0;
                if let Some(name) = theme::all_names(&self.config.themes).get(form.fields[10].choice) {
                    s.theme = name.clone();
                }
                self.system_clipboard = s.clipboard;
                if s.ssh_binary.is_empty() {
                    s.ssh_binary = "ssh".into();
                }
                if s.scp_binary.is_empty() {
                    s.scp_binary = "scp".into();
                }
                if self.mouse != s.mouse {
                    self.mouse = s.mouse;
                    self.mouse_dirty = true;
                }
                self.save_config();
                self.notify("Settings saved");
                self.apply_theme();
            }
        }
        None
    }

    fn cancel_modal(&mut self) {
        match self.modals.pop() {
            Some(Modal::Form(mut form)) => match std::mem::replace(&mut form.kind, FormKind::Settings) {
                // Carry on without stored secrets.
                FormKind::VaultUnlock { then } | FormKind::VaultCreate { then } => {
                    self.run_deferred(then, false)
                }
                // Dropping `reply` tells the waiting task the user declined.
                _ => {}
            },
            Some(Modal::Confirm(_)) | Some(Modal::Menu(_)) | Some(Modal::Theme(_)) | Some(Modal::Help) | None => {}
        }
    }

    fn settings_form(&mut self) {
        let s = self.config.settings.clone();
        let fields = vec![
            Field::text("Prefix key", s.prefix),
            Field::text("ssh binary", s.ssh_binary),
            Field::text("scp binary", s.scp_binary),
            Field::text("Local shell", s.shell),
            Field::text("Scrollback lines", s.scrollback.to_string()),
            Field::choice("Password autofill", vec!["on", "off"], (!s.autofill) as usize),
            Field::choice("Mouse at startup", vec!["on", "off"], (!s.mouse) as usize),
            Field::text("Pass-through key", s.passthrough_key),
            Field::text("Open at startup", s.startup),
            Field::choice(
                "Clipboard",
                vec!["built-in (Alis writes it)", "terminal only (OSC 52)"],
                (!self.system_clipboard) as usize,
            ),
            Field::options(
                "Colour theme",
                theme::all_names(&self.config.themes),
                theme::position(&s.theme, &self.config.themes),
            ),
        ];
        self.form(
            "Settings",
            "Local shell: empty = platform default (started from MSYS2 / Git Bash: that shell). Scrollback applies to new panes.\n\
             Pass-through key (f1-f12): sends every key, the prefix too, to the pane.\n\
             Open at startup: name of a layout preset, connection or folder.\n\
             Colour theme: the named palettes need a terminal with 24-bit colour. The prefix \
             key followed by T lists the themes too, and has the editor for your own.",
            fields,
            FormKind::Settings,
        );
    }

    fn scp_form(&mut self, host: Host) {
        let fields = vec![
            Field::choice("Direction", vec!["download (remote → local)", "upload (local → remote)"], 0),
            Field::text("Remote path", ""),
            Field::text("Local path", "."),
        ];
        let note = format!(
            "Runs the system scp binary against {} in a new tab (recursive).",
            host.display()
        );
        self.form("Transfer with scp", &note, fields, FormKind::Scp { host });
    }

    fn choose(&mut self, index: usize) {
        let Some(Modal::Confirm(mut c)) = self.modals.pop() else { return };
        let key = c.buttons.get(index).map(|b| b.1).unwrap_or('n');
        let yes = key == 'y';
        if matches!(c.action, ConfirmAction::Secret(_)) {
            // (Dropping the dialog would no longer know what it showed.)
            zeroize::Zeroize::zeroize(&mut c.text);
        }
        match std::mem::replace(&mut c.action, ConfirmAction::Quit) {
            ConfirmAction::Secret(text) if key == 'c' => {
                self.copy(text.to_string());
                self.notify("Copied to the clipboard");
            }
            ConfirmAction::SetMaster if yes => self.vault_password(),
            ConfirmAction::DiscardTheme if yes => {
                if matches!(self.modals.last(), Some(Modal::Theme(_))) {
                    self.modals.pop();
                }
            }
            ConfirmAction::DeleteTheme(name) if yes => {
                self.config.themes.retain(|t| !t.name.eq_ignore_ascii_case(&name));
                if self.config.settings.theme.eq_ignore_ascii_case(&name) {
                    self.config.settings.theme = "default".to_string();
                }
                self.save_config();
                self.notify(format!("Theme '{name}' removed"));
                self.apply_theme();
            }
            ConfirmAction::DeleteTool(index) if yes => {
                if index < self.config.tools.len() {
                    let tool = self.config.tools.remove(index);
                    self.save_config();
                    self.notify(format!("Program '{}' removed", tool.name));
                }
            }
            ConfirmAction::Quit => self.should_quit = yes,
            ConfirmAction::DeleteNode(path) if yes => {
                if let Some(node) = self.config.remove(&path) {
                    for id in Config::host_ids(&node) {
                        let _ = self.vault.remove(&id);
                    }
                    self.save_config();
                    self.clamp_sidebar();
                }
            }
            ConfirmAction::ClosePane(id) if yes => self.close_pane(id),
            ConfirmAction::CloseTab(index) if yes => self.close_tab(index),
            ConfirmAction::DeleteFile { pane, which, name, is_dir } if yes => {
                if let Some(b) = self.browser(pane) {
                    b.delete(which, &name, is_dir);
                }
            }
            ConfirmAction::HostKey { reply } => {
                if let Some(reply) = reply {
                    let answer = match key {
                        'y' => Some("yes".to_string()),
                        'o' => Some("once".to_string()),
                        _ => None,
                    };
                    let _ = reply.send(answer);
                }
            }
            _ => {}
        }
    }

    fn modal_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match self.modals.last_mut() {
            Some(Modal::Help) => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.help_scroll = self.help_scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => self.help_scroll += 1,
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                KeyCode::PageDown => self.help_scroll += 10,
                _ => {
                    self.modals.pop();
                }
            },
            Some(Modal::Theme(_)) => self.theme_key(key),
            Some(Modal::Menu(menu)) => {
                let n = menu.items.len().max(1);
                let tools = matches!(menu.target, MenuTarget::Tools(_));
                let themes = matches!(menu.target, MenuTarget::Themes);
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => menu.sel = (menu.sel + n - 1) % n,
                    KeyCode::Down | KeyCode::Char('j') => menu.sel = (menu.sel + 1) % n,
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let sel = menu.sel;
                        self.run_menu(sel);
                    }
                    // The programs can be changed right where they are listed.
                    KeyCode::Char(c @ ('e' | 'd' | 'a')) if tools => {
                        let sel = menu.sel;
                        self.modals.pop();
                        match (c, self.config.tools.get(sel)) {
                            ('e', Some(_)) => self.tool_form(Some(sel)),
                            ('d', Some(tool)) => {
                                let text = format!("Remove the program '{}'?", tool.name);
                                self.confirm("Remove program", text, ConfirmAction::DeleteTool(sel));
                            }
                            ('a', _) => self.tool_form(None),
                            _ => {}
                        }
                    }
                    // So can the themes: edit, make a copy, remove.
                    KeyCode::Char(c @ ('e' | 'n' | 'd')) if themes => {
                        let sel = menu.sel;
                        self.modals.pop();
                        let names = theme::all_names(&self.config.themes);
                        let name = names.get(sel).cloned().unwrap_or_else(|| self.config.settings.theme.clone());
                        match c {
                            'd' if sel >= names.len() => {}
                            'd' if theme::is_built_in(&name) => {
                                self.notify(format!("'{name}' is built in: only themes of your own can be removed"));
                            }
                            'd' => {
                                let text = format!("Remove the theme '{name}'?");
                                self.confirm("Remove theme", text, ConfirmAction::DeleteTheme(name));
                            }
                            'e' => self.theme_editor(&name, false),
                            _ => self.theme_editor(&name, true),
                        }
                    }
                    _ => {
                        self.modals.pop();
                    }
                }
            }
            Some(Modal::Confirm(c)) => {
                let n = c.buttons.len();
                match key.code {
                    KeyCode::Esc => {
                        let last = n - 1;
                        self.choose(last);
                    }
                    KeyCode::Enter => {
                        let sel = c.sel;
                        self.choose(sel);
                    }
                    KeyCode::Left | KeyCode::BackTab => c.sel = (c.sel + n - 1) % n,
                    KeyCode::Right | KeyCode::Tab => c.sel = (c.sel + 1) % n,
                    KeyCode::Char(ch) => {
                        let ch = ch.to_ascii_lowercase();
                        if let Some(i) = c.buttons.iter().position(|b| b.1 == ch) {
                            self.choose(i);
                        }
                    }
                    _ => {}
                }
            }
            Some(Modal::Form(form)) => {
                let n = form.fields.len();
                let field = &mut form.fields[form.focus];
                let is_choice = matches!(field.kind, FieldKind::Choice(_));
                match key.code {
                    KeyCode::Esc => self.cancel_modal(),
                    KeyCode::Enter => {
                        if let Some(Modal::Form(form)) = self.modals.pop() {
                            if let Some(back) = self.submit_form(form) {
                                self.modals.push(Modal::Form(back));
                            }
                        }
                    }
                    KeyCode::Tab | KeyCode::Down => form.focus = (form.focus + 1) % n,
                    KeyCode::BackTab | KeyCode::Up => form.focus = (form.focus + n - 1) % n,
                    KeyCode::Left if is_choice => field.cycle(false),
                    KeyCode::Right if is_choice => field.cycle(true),
                    KeyCode::Char(' ') if is_choice => field.cycle(true),
                    KeyCode::Backspace if !is_choice => {
                        field.value.pop();
                    }
                    KeyCode::Char('u') if ctrl && !is_choice => field.value.clear(),
                    KeyCode::Char(c) if !ctrl && !is_choice => field.value.push(c),
                    _ => {}
                }
            }
            None => {}
        }
    }

    fn modal_mouse(&mut self, m: MouseEvent) {
        let (x, y) = (m.column, m.row);
        match self.modals.last_mut() {
            Some(Modal::Help) => {
                match m.kind {
                    MouseEventKind::ScrollUp => self.help_scroll = self.help_scroll.saturating_sub(3),
                    MouseEventKind::ScrollDown => self.help_scroll += 3,
                    MouseEventKind::Down(_) => {
                        self.modals.pop();
                    }
                    _ => {}
                }
                return;
            }
            Some(Modal::Theme(editor)) => {
                let last = theme::PART_COUNT - 1;
                let row = self.geom.theme_rows.iter().find(|(r, _)| hit(*r, x, y)).map(|r| r.1);
                match (m.kind, row) {
                    (MouseEventKind::ScrollUp, _) => editor.sel = editor.sel.saturating_sub(3),
                    (MouseEventKind::ScrollDown, _) => editor.sel = (editor.sel + 3).min(last),
                    // A click selects a part; one more starts typing its colour.
                    (MouseEventKind::Down(MouseButton::Left), Some(i)) => {
                        let again = editor.sel == i && editor.input.is_none();
                        editor.sel = i;
                        editor.input = again.then(|| (EditorInput::Color, String::new()));
                    }
                    _ => {}
                }
                return;
            }
            Some(Modal::Menu(menu)) => {
                let item = self.geom.menu_items.iter().find(|(r, _)| hit(*r, x, y)).map(|i| i.1);
                match (m.kind, item) {
                    (MouseEventKind::Down(MouseButton::Left), Some(i)) => self.run_menu(i),
                    (MouseEventKind::Down(_), _) => {
                        self.modals.pop();
                    }
                    (MouseEventKind::Moved, Some(i)) => menu.sel = i,
                    _ => {}
                }
                return;
            }
            _ => {}
        }
        if m.kind != MouseEventKind::Down(MouseButton::Left) {
            return;
        }
        let field = self.geom.fields.iter().find(|(r, _)| hit(*r, x, y)).map(|f| f.1);
        let button = self.geom.buttons.iter().find(|(r, _)| hit(*r, x, y)).map(|b| b.1);
        match self.modals.last_mut() {
            Some(Modal::Help) | Some(Modal::Menu(_)) | Some(Modal::Theme(_)) => {}
            Some(Modal::Confirm(_)) => {
                if let Some(i) = button {
                    self.choose(i);
                }
            }
            Some(Modal::Form(form)) => {
                if let Some(i) = field {
                    if form.focus == i || matches!(form.fields[i].kind, FieldKind::Choice(_)) {
                        form.fields[i].cycle(true);
                    }
                    form.focus = i;
                } else if button == Some(0) {
                    self.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                } else if button == Some(1) {
                    self.cancel_modal();
                }
            }
            None => {}
        }
    }

    // -----------------------------------------------------------------------
    // Sidebar
    // -----------------------------------------------------------------------

    pub fn rows(&self) -> Vec<Row> {
        self.config.rows(&self.sidebar.filter)
    }

    fn selected_row(&self) -> Option<Row> {
        self.rows().into_iter().nth(self.sidebar.sel)
    }

    fn clamp_sidebar(&mut self) {
        let n = self.rows().len();
        self.sidebar.sel = self.sidebar.sel.min(n.saturating_sub(1));
    }

    fn select_path(&mut self, path: &[usize]) {
        if let Some(i) = self.rows().iter().position(|r| r.path == path) {
            self.sidebar.sel = i;
        }
    }

    fn move_sidebar(&mut self, delta: isize) {
        let n = self.rows().len() as isize;
        if n > 0 {
            self.sidebar.sel = (self.sidebar.sel as isize + delta).clamp(0, n - 1) as usize;
        }
    }

    fn selected_host(&self) -> Option<Host> {
        let row = self.selected_row()?;
        match self.config.node(&row.path)? {
            CfgNode::Host(h) => Some(h.clone()),
            _ => None,
        }
    }

    fn toggle_folder(&mut self, path: &[usize], open: Option<bool>) {
        if let Some(CfgNode::Folder(f)) = self.config.node_mut(path) {
            f.expanded = open.unwrap_or(!f.expanded);
            self.save_config();
        }
    }

    fn activate_row(&mut self, place: Place, what: What) {
        let Some(row) = self.selected_row() else { return };
        if row.is_folder {
            self.toggle_folder(&row.path, None);
        } else if row.is_preset {
            if let Some(CfgNode::Preset(preset)) = self.config.node(&row.path).cloned() {
                self.open_preset(&preset);
            }
        } else if let Some(host) = self.selected_host() {
            self.open_host(host, place, what);
        }
    }

    fn sidebar_key(&mut self, key: KeyEvent) {
        if self.sidebar.filtering {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc => {
                    self.sidebar.filter.clear();
                    self.sidebar.filtering = false;
                }
                // Open what was found; a folder just keeps the search.
                KeyCode::Enter => {
                    self.sidebar.filtering = false;
                    if let Some(row) = self.selected_row().filter(|r| !r.is_folder) {
                        self.show_path(&row.path);
                        self.activate_row(Place::NewTab, What::Shell);
                    }
                }
                // Keep what was found on show, for the other keys to work on.
                KeyCode::Tab => self.sidebar.filtering = false,
                KeyCode::Backspace => {
                    self.sidebar.filter.pop();
                    self.sidebar.sel = 0;
                }
                KeyCode::Char('u') if ctrl => {
                    self.sidebar.filter.clear();
                    self.sidebar.sel = 0;
                }
                KeyCode::Down => self.move_sidebar(1),
                KeyCode::Up => self.move_sidebar(-1),
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.sidebar.filter.push(c);
                    self.sidebar.sel = 0;
                }
                _ => {}
            }
            self.clamp_sidebar();
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_sidebar(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_sidebar(1),
            KeyCode::PageUp => self.move_sidebar(-10),
            KeyCode::PageDown => self.move_sidebar(10),
            KeyCode::Home => self.sidebar.sel = 0,
            KeyCode::End => self.move_sidebar(isize::MAX / 2),
            KeyCode::Enter => self.activate_row(Place::NewTab, What::Shell),
            KeyCode::Char('v') => self.activate_row(Place::Split(Dir::Horizontal), What::Shell),
            KeyCode::Char('s') => self.activate_row(Place::Split(Dir::Vertical), What::Shell),
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => self.sidebar.filtering = true,
            KeyCode::Char('f') => self.activate_row(Place::NewTab, What::Files),
            KeyCode::Char('F') => self.activate_row(Place::Split(Dir::Horizontal), What::Files),
            KeyCode::Char('t') => {
                if let Some(host) = self.selected_host() {
                    self.scp_form(host);
                }
            }
            KeyCode::Char('l') => self.open_local(Place::NewTab),
            KeyCode::Right => {
                if let Some(row) = self.selected_row().filter(|r| r.is_folder) {
                    self.toggle_folder(&row.path, Some(true));
                }
            }
            KeyCode::Left => {
                if let Some(row) = self.selected_row() {
                    if row.is_folder && row.expanded {
                        self.toggle_folder(&row.path, Some(false));
                    } else if row.path.len() > 1 {
                        let parent = row.path[..row.path.len() - 1].to_vec();
                        self.select_path(&parent);
                    }
                }
            }
            KeyCode::Char('a') => self.host_form(None),
            KeyCode::Char('n') => self.folder_form(None),
            KeyCode::Char('g') => {
                if let Some(row) = self.selected_row() {
                    if row.is_folder {
                        let hosts = self.config.hosts_under(&row.path);
                        self.open_grid(hosts);
                    } else if row.is_preset {
                        self.activate_row(Place::NewTab, What::Shell);
                    } else if let Some(host) = self.selected_host() {
                        self.open_grid(vec![host; 4]);
                    }
                }
            }
            KeyCode::Char('b') => self.toggle_sidebar(),
            KeyCode::Char('<') | KeyCode::Char('>') => {
                self.config.set_all_expanded(key.code == KeyCode::Char('>'));
                self.save_config();
            }
            KeyCode::Char('x') => self.export_form(),
            KeyCode::Char('e') => self.edit_selected(),
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(row) = self.selected_row() {
                    let what = if row.is_folder {
                        "folder (and everything in it)"
                    } else if row.is_preset {
                        "layout preset"
                    } else {
                        "connection"
                    };
                    let text = format!("Delete {what} '{}'?", row.name);
                    self.confirm("Delete", text, ConfirmAction::DeleteNode(row.path));
                }
            }
            KeyCode::Char('J') | KeyCode::Char('K') => {
                if let Some(row) = self.selected_row() {
                    let down = key.code == KeyCode::Char('J');
                    if let Some(path) = self.config.move_node(&row.path, down) {
                        self.save_config();
                        self.select_path(&path);
                    }
                }
            }
            KeyCode::Char('/') => {
                self.sidebar.filtering = true;
                self.sidebar.filter.clear();
            }
            KeyCode::Char('D') => {
                let on = !self.config.settings.list_details;
                self.config.settings.list_details = on;
                self.save_config();
                self.notify(if on { "Addresses are shown in the list" } else { "The list shows names only" });
            }
            KeyCode::Char('I') => {
                let on = !self.config.settings.quick_view;
                self.config.settings.quick_view = on;
                self.save_config();
                self.notify(if on { "Quick view is shown under the list" } else { "Quick view is hidden" });
            }
            KeyCode::Char('p') => match self.selected_host() {
                Some(host) => self.reveal(&host.id),
                None => self.notify("Select a connection to see its stored password"),
            },
            KeyCode::Char('o') => {
                let host = self.selected_host();
                let list = self.geom.sidebar_list;
                let row = self.sidebar.sel.saturating_sub(self.sidebar.scroll) as u16;
                self.tools_menu(host, (list.x + 2, list.y + row + 1));
            }
            KeyCode::Char('i') => self.import_form(),
            KeyCode::Char('?') => self.show_help(),
            KeyCode::Char('q') => self.request_quit(),
            KeyCode::Esc => {
                if !self.sidebar.filter.is_empty() {
                    self.sidebar.filter.clear();
                } else if !self.tabs.is_empty() {
                    self.focus = Focus::Pane;
                }
            }
            KeyCode::Tab => {
                if !self.tabs.is_empty() {
                    self.focus = Focus::Pane;
                }
            }
            _ => {}
        }
        self.clamp_sidebar();
    }

    // -----------------------------------------------------------------------
    // Keyboard
    // -----------------------------------------------------------------------

    fn request_quit(&mut self) {
        let alive = self.alive_count();
        if alive == 0 {
            self.should_quit = true;
        } else {
            self.confirm("Quit", format!("Quit and close {alive} active session(s)?"), ConfirmAction::Quit);
        }
    }

    fn is_prefix(&self, key: &KeyEvent) -> bool {
        key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char(c) if c.to_ascii_lowercase() == self.config.settings.prefix_char())
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if !self.modals.is_empty() {
            return self.modal_key(key);
        }
        if self.focus == Focus::Pane {
            let fkey = self.config.settings.passthrough_fkey();
            let toggle = key.code == KeyCode::F(fkey) && key.modifiers.is_empty();
            if let Some(s) = self.focused_term() {
                if toggle {
                    s.passthrough = !s.passthrough;
                    let on = s.passthrough;
                    self.prefix_armed = false;
                    self.notify(if on {
                        format!("Pass-through ON: every key goes to this pane, the prefix too. F{fkey} leaves.")
                    } else {
                        "Pass-through OFF".to_string()
                    });
                    return;
                }
                if s.passthrough {
                    return self.pane_key(key);
                }
            }
        }
        if self.prefix_armed {
            self.prefix_armed = false;
            return self.prefix_command(key);
        }
        if self.is_prefix(&key) {
            self.prefix_armed = true;
            return;
        }
        match self.focus {
            Focus::Sidebar => self.sidebar_key(key),
            Focus::Pane => self.pane_key(key),
        }
    }

    fn prefix_command(&mut self, key: KeyEvent) {
        if self.is_prefix(&key) {
            // Prefix twice: pass the key itself through.
            if self.focus == Focus::Pane {
                self.type_key(key);
            }
            return;
        }
        let ctrl = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let side = match key.code {
            KeyCode::Left | KeyCode::Char('h') => Some(Side::Left),
            KeyCode::Right | KeyCode::Char('l') => Some(Side::Right),
            KeyCode::Up | KeyCode::Char('k') => Some(Side::Up),
            KeyCode::Down | KeyCode::Char('j') => Some(Side::Down),
            _ => None,
        };
        if let Some(side) = side {
            if ctrl {
                let area = self.geom.workspace;
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    let focus = tab.focus;
                    tab.root.resize(focus, side, 4, area);
                }
            } else {
                self.move_focus(side);
            }
            return;
        }
        match key.code {
            KeyCode::Char('%') | KeyCode::Char('|') | KeyCode::Char('v') => {
                self.split_focused(Dir::Horizontal)
            }
            KeyCode::Char('"') | KeyCode::Char('-') | KeyCode::Char('s') => {
                self.split_focused(Dir::Vertical)
            }
            KeyCode::Char('c') => self.open_local(Place::NewTab),
            KeyCode::Char('x') => {
                if let Some(id) = self.focused_pane() {
                    self.request_close_pane(id);
                }
            }
            KeyCode::Char('X') | KeyCode::Char('&') => {
                if !self.tabs.is_empty() {
                    let index = self.active_tab;
                    self.confirm(
                        "Close tab",
                        "Close this tab and all of its panes?".into(),
                        ConfirmAction::CloseTab(index),
                    );
                }
            }
            KeyCode::Char('z') => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    tab.zoomed = !tab.zoomed;
                }
            }
            KeyCode::Char('n') => {
                if !self.tabs.is_empty() {
                    self.select_tab((self.active_tab + 1) % self.tabs.len());
                }
            }
            KeyCode::Char('p') => {
                if !self.tabs.is_empty() {
                    self.select_tab((self.active_tab + self.tabs.len() - 1) % self.tabs.len());
                }
            }
            KeyCode::Char(c @ '1'..='9') => self.select_tab(c as usize - '1' as usize),
            KeyCode::Char('o') => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    let panes = tab.root.panes();
                    let i = panes.iter().position(|p| *p == tab.focus).unwrap_or(0);
                    tab.focus = panes[(i + 1) % panes.len()];
                    self.focus = Focus::Pane;
                }
            }
            KeyCode::Tab | KeyCode::Char('t') => {
                self.focus = match self.focus {
                    Focus::Pane => {
                        self.sidebar.visible = true;
                        Focus::Sidebar
                    }
                    Focus::Sidebar if !self.tabs.is_empty() => Focus::Pane,
                    f => f,
                };
            }
            KeyCode::Char('b') => self.toggle_sidebar(),
            KeyCode::Char('S') => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    tab.sync = !tab.sync;
                    let on = tab.sync;
                    self.notify(if on {
                        "Synchronized input ON: typing and pasting go to every terminal pane of this tab"
                    } else {
                        "Synchronized input OFF"
                    });
                }
            }
            KeyCode::Char('P') => {
                let fkey = self.config.settings.passthrough_fkey();
                if let Some(s) = self.focused_term() {
                    s.passthrough = true;
                    self.focus = Focus::Pane;
                    self.notify(format!(
                        "Pass-through ON: every key goes to this pane, the prefix too. F{fkey} leaves."
                    ));
                }
            }
            KeyCode::Char('y') => {
                self.system_clipboard = !self.system_clipboard;
                self.config.settings.clipboard = self.system_clipboard;
                self.clip = None;
                self.save_config();
                self.notify(if self.system_clipboard {
                    "Built-in clipboard ON: Alis writes the system clipboard itself; right-click pastes from it"
                } else {
                    "Built-in clipboard OFF: selections are handed to your terminal (OSC 52), which does the copying"
                });
            }
            KeyCode::Char('W') => self.preset_form(),
            KeyCode::Char('K') => self.vault_password(),
            KeyCode::Char('T') => self.themes_menu(),
            KeyCode::F(3) | KeyCode::Char('/') => {
                if self.focused_term().map(|s| s.search_open()).is_some() {
                    self.focus = Focus::Pane;
                } else {
                    self.notify("Search works in terminal panes");
                }
            }
            KeyCode::Char('e') => {
                let host = self.focused_pane().and_then(|id| match self.panes.get(&id) {
                    Some(PaneKind::Term(s)) => s.target.host().cloned(),
                    Some(PaneKind::Files(b)) => Some(b.host.clone()),
                    None => None,
                });
                let at = self.focused_pane().and_then(|id| self.geom.panes.iter().find(|p| p.0 == id));
                let at = at.map_or((2, 2), |(_, _, inner)| (inner.x + 1, inner.y));
                self.tools_menu(host, at);
            }
            KeyCode::Char('f') | KeyCode::Char('g') => {
                // The host of the focused pane and, if known, the directory
                // its shell is in: the file browser opens right there.
                let found = self.focused_pane().and_then(|id| match self.panes.get(&id) {
                    Some(PaneKind::Term(s)) => match &s.target {
                        Target::Ssh(h) | Target::Tool(h) => Some((h.clone(), s.cwd.clone())),
                        Target::Program(p) => p.host.clone().map(|h| (h, None)),
                        Target::Local => None,
                    },
                    Some(PaneKind::Files(b)) => {
                        Some((b.host.clone(), Some(b.remote.path.clone()).filter(|p| !p.is_empty())))
                    }
                    None => None,
                });
                match found {
                    Some((host, dir)) if key.code == KeyCode::Char('f') => {
                        let what = dir.map_or(What::Files, What::FilesAt);
                        self.open_host(host, Place::Split(Dir::Horizontal), what)
                    }
                    Some((host, _)) => self.scp_form(host),
                    None => self.notify("This pane is not connected to a host"),
                }
            }
            KeyCode::Char('m') => {
                self.mouse = !self.mouse;
                self.mouse_dirty = true;
                self.notify(if self.mouse {
                    "Mouse mode ON (clicks handled by Alis)"
                } else {
                    "Mouse mode OFF (terminal's native selection works)"
                });
            }
            KeyCode::Char('r') => {
                if let Some(id) = self.focused_pane() {
                    self.reconnect(id);
                }
            }
            KeyCode::PageUp | KeyCode::Char('[') => {
                if let Some(s) = self.focused_term() {
                    let page = s.rows.max(2) as isize - 1;
                    s.scroll(page);
                }
            }
            KeyCode::PageDown => {
                if let Some(s) = self.focused_term() {
                    let page = s.rows.max(2) as isize - 1;
                    s.scroll(-page);
                }
            }
            KeyCode::Char(',') => self.settings_form(),
            KeyCode::Char('L') => {
                if self.vault.is_keyfile() {
                    self.notify("This vault has no master password, so there is nothing to lock (prefix K sets one)");
                } else {
                    self.vault.lock();
                    self.notify("Vault locked");
                }
            }
            KeyCode::Char('?') => self.show_help(),
            KeyCode::Char('q') => self.request_quit(),
            _ => {}
        }
    }

    fn pane_key(&mut self, key: KeyEvent) {
        let Some(id) = self.focused_pane() else {
            self.focus = Focus::Sidebar;
            return;
        };
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match self.panes.get_mut(&id) {
            Some(PaneKind::Term(s)) if s.search.is_some() => self.search_key(id, key),
            Some(PaneKind::Term(s)) => {
                if shift && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                    let page = (s.rows.max(4) / 2) as isize;
                    s.scroll(if key.code == KeyCode::PageUp { page } else { -page });
                } else if !s.is_alive() {
                    match key.code {
                        KeyCode::Enter | KeyCode::Char('r') => self.reconnect(id),
                        KeyCode::Char('q') | KeyCode::Char('x') => self.close_pane(id),
                        _ => {}
                    }
                } else {
                    self.type_key(key);
                }
            }
            Some(PaneKind::Files(_)) => self.files_key(id, key),
            None => {}
        }
    }

    fn files_key(&mut self, pane: PaneId, key: KeyEvent) {
        let page = self
            .geom
            .files
            .iter()
            .find(|(p, _, _)| *p == pane)
            .map(|(_, _, r)| r.height.max(2) as isize - 1)
            .unwrap_or(10);
        let Some(b) = self.browser(pane) else { return };
        if b.panel().filtering {
            let panel = b.panel_mut();
            match key.code {
                KeyCode::Esc => {
                    panel.filter.clear();
                    panel.filtering = false;
                }
                KeyCode::Enter => panel.filtering = false,
                KeyCode::Backspace => {
                    panel.filter.pop();
                }
                KeyCode::Up => return panel.move_sel(-1),
                KeyCode::Down => return panel.move_sel(1),
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => panel.filter.push(c),
                _ => return,
            }
            return panel.refresh_view();
        }
        match key.code {
            KeyCode::Char('g') => {
                let which = b.active;
                let path = b.panel().path.clone();
                let side = if which == Which::Local { "this computer" } else { "the remote host" };
                let note = format!(
                    "Directory on {side}. ~ is the home directory; a path that does not start \
                     at the root is relative to the directory shown. Ctrl+U clears the field."
                );
                self.form("Go to directory", &note, vec![Field::text("Path", path)], FormKind::Goto { pane, which });
            }
            KeyCode::Char('s') => b.panel_mut().cycle_sort(),
            KeyCode::Char('S') => {
                let panel = b.panel_mut();
                panel.reverse = !panel.reverse;
                panel.refresh_view();
            }
            KeyCode::Char('/') => {
                let panel = b.panel_mut();
                panel.filter.clear();
                panel.filtering = true;
                panel.refresh_view();
            }
            KeyCode::Char('.') => {
                let panel = b.panel_mut();
                panel.show_hidden = !panel.show_hidden;
                panel.refresh_view();
                let shown = panel.show_hidden;
                b.info(if shown { "Showing dotfiles" } else { "Hiding dotfiles" });
            }
            KeyCode::Up | KeyCode::Char('k') => b.panel_mut().move_sel(-1),
            KeyCode::Down | KeyCode::Char('j') => b.panel_mut().move_sel(1),
            KeyCode::PageUp => b.panel_mut().move_sel(-page),
            KeyCode::PageDown => b.panel_mut().move_sel(page),
            KeyCode::Home => b.panel_mut().sel = 0,
            KeyCode::End => b.panel_mut().move_sel(isize::MAX / 2),
            KeyCode::Tab | KeyCode::Left | KeyCode::Right => {
                b.active = match (key.code, b.active) {
                    (KeyCode::Left, _) => Which::Local,
                    (KeyCode::Right, _) => Which::Remote,
                    (_, Which::Local) => Which::Remote,
                    (_, Which::Remote) => Which::Local,
                };
            }
            KeyCode::Enter => {
                let is_dir = b.panel().selected().is_some_and(|e| e.is_dir);
                if is_dir { b.enter() } else { b.transfer() }
            }
            KeyCode::Backspace => b.go_up(),
            KeyCode::F(5) | KeyCode::Char('c') => b.transfer(),
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => b.refresh(),
            KeyCode::Char('R') => {
                if matches!(b.status, Status::Closed(_)) {
                    self.reconnect(pane);
                } else {
                    b.refresh();
                }
            }
            KeyCode::Esc => {
                if b.busy {
                    b.cancel();
                } else if !b.panel().filter.is_empty() {
                    let panel = b.panel_mut();
                    panel.filter.clear();
                    panel.refresh_view();
                }
            }
            KeyCode::F(7) | KeyCode::Char('m') => {
                self.form(
                    "New directory",
                    "",
                    vec![Field::text("Name", "")],
                    FormKind::Mkdir { pane },
                );
            }
            KeyCode::F(2) | KeyCode::Char('r') => {
                if let Some(name) = b.panel().selected().map(|e| e.name.clone()).filter(|n| n != "..") {
                    self.form(
                        "Rename",
                        "",
                        vec![Field::text("New name", name.clone())],
                        FormKind::Rename { pane, from: name },
                    );
                }
            }
            KeyCode::F(8) | KeyCode::Delete | KeyCode::Char('d') => {
                let which = b.active;
                let side = if which == Which::Local { "LOCAL" } else { "REMOTE" };
                if let Some(e) = b.panel().selected().cloned().filter(|e| e.name != "..") {
                    let kind = if e.is_dir { "directory and all its contents" } else { "file" };
                    let text = format!("Delete {side} {kind}?\n\n{}", e.name);
                    self.confirm(
                        "Delete",
                        text,
                        ConfirmAction::DeleteFile { pane, which, name: e.name, is_dir: e.is_dir },
                    );
                }
            }
            _ => {}
        }
    }

    fn on_paste(&mut self, text: &str) {
        if let Some(Modal::Theme(ThemeEditor { input: Some((_, typed)), .. })) = self.modals.last_mut() {
            typed.extend(text.chars().filter(|c| !c.is_control()));
            return;
        }
        if let Some(Modal::Form(form)) = self.modals.last_mut() {
            let field = &mut form.fields[form.focus];
            if !matches!(field.kind, FieldKind::Choice(_)) {
                field.value.extend(text.chars().filter(|c| !c.is_control()));
            }
            return;
        }
        if !self.modals.is_empty() {
            return;
        }
        match self.focus {
            Focus::Sidebar if self.sidebar.filtering => {
                self.sidebar.filter.extend(text.chars().filter(|c| !c.is_control()));
            }
            Focus::Pane => {
                let files = self.focused_pane().and_then(|id| self.browser(id));
                match files {
                    Some(b) if b.panel().filtering => {
                        let panel = b.panel_mut();
                        panel.filter.extend(text.chars().filter(|c| !c.is_control()));
                        panel.refresh_view();
                    }
                    Some(_) => {}
                    None => self.paste_into_panes(text),
                }
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // Mouse
    // -----------------------------------------------------------------------

    fn is_double_click(&mut self, x: u16, y: u16) -> bool {
        let now = Instant::now();
        let double = matches!(self.last_click, Some((t, lx, ly))
            if lx == x && ly == y && now.duration_since(t) < Duration::from_millis(450));
        self.last_click = if double { None } else { Some((now, x, y)) };
        double
    }

    pub fn on_mouse(&mut self, m: MouseEvent) {
        if !self.modals.is_empty() {
            return self.modal_mouse(m);
        }
        let (x, y) = (m.column, m.row);

        // A drag in progress owns the mouse until the button is released.
        match m.kind {
            MouseEventKind::Drag(MouseButton::Left) => {
                match &self.drag {
                    Some(Drag::Divider { path, dir, area }) => {
                        let pos = if *dir == Dir::Horizontal { x } else { y };
                        let (path, area) = (path.clone(), *area);
                        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                            tab.root.drag_divider(&path, area, pos);
                        }
                    }
                    Some(Drag::Sidebar) => {
                        let max = self.geom.sidebar.width + self.geom.workspace.width;
                        let width = (x + 1).clamp(14, max.saturating_sub(20).max(14));
                        self.config.settings.sidebar_width = width;
                    }
                    Some(Drag::Select { pane }) => {
                        let pane = *pane;
                        if let Some((row, col)) = self.cell_in_pane(pane, x, y, true) {
                            if let Some(PaneKind::Term(s)) = self.panes.get_mut(&pane) {
                                if let Some(sel) = s.selection.as_mut() {
                                    sel.end = (row, col);
                                }
                            }
                        }
                    }
                    Some(Drag::Forward { pane }) => {
                        let pane = *pane;
                        self.forward_mouse(pane, m, true);
                    }
                    None => {}
                }
                if self.drag.is_some() {
                    return;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(drag) = self.drag.take() {
                    match drag {
                        Drag::Select { pane } => {
                            if let Some(PaneKind::Term(s)) = self.panes.get_mut(&pane) {
                                let single = s.selection.is_some_and(|sel| sel.start == sel.end);
                                if single {
                                    s.selection = None;
                                } else if let Some(text) = s.selected_text() {
                                    self.copy(text);
                                    self.notify(if self.system_clipboard {
                                        "Copied selection to clipboard (right-click pastes)"
                                    } else {
                                        "Selection handed to your terminal's clipboard (OSC 52)"
                                    });
                                }
                            }
                        }
                        Drag::Forward { pane } => {
                            self.forward_mouse(pane, m, true);
                        }
                        Drag::Sidebar => self.save_config(),
                        Drag::Divider { .. } => {}
                    }
                    return;
                }
            }
            _ => {}
        }

        let over_sidebar = self.sidebar.visible && hit(self.geom.sidebar, x, y);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let double = self.is_double_click(x, y);
                if let Some(index) = self.geom.tabs.iter().find(|(r, _)| hit(*r, x, y)).map(|t| t.1) {
                    self.select_tab(index);
                } else if hit(self.geom.new_tab, x, y) {
                    self.open_local(Place::NewTab);
                } else if hit(self.geom.sidebar_toggle, x, y) {
                    self.toggle_sidebar();
                } else if over_sidebar {
                    self.sidebar_click(x, y, double);
                } else if let Some(d) = self.divider_at(x, y) {
                    self.drag = Some(Drag::Divider { path: d.path, dir: d.dir, area: d.area });
                } else if let Some((pane, _, inner)) = self.pane_at(x, y) {
                    if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                        tab.focus = pane;
                    }
                    self.focus = Focus::Pane;
                    if hit(inner, x, y) {
                        self.pane_mouse(pane, m, double);
                    }
                }
            }
            MouseEventKind::Down(button @ (MouseButton::Right | MouseButton::Middle)) => {
                let ch = KeyCode::Char;
                if let Some(index) = self.geom.tabs.iter().find(|(r, _)| hit(*r, x, y)).map(|t| t.1) {
                    self.select_tab(index);
                    if button == MouseButton::Middle {
                        self.prefix_command(KeyEvent::new(ch('X'), KeyModifiers::NONE));
                    } else {
                        let items = [
                            ("Close tab", ch('X')),
                            ("Zoom pane on / off", ch('z')),
                            ("Synchronize input on / off", ch('S')),
                            ("Save layout as preset", ch('W')),
                        ];
                        self.menu("Tab", (x, y + 1), MenuTarget::Prefix, &items);
                    }
                } else if over_sidebar {
                    if button == MouseButton::Right {
                        self.sidebar_menu(x, y);
                    }
                } else if let Some((pane, _, inner)) = self.pane_at(x, y) {
                    if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                        tab.focus = pane;
                    }
                    self.focus = Focus::Pane;
                    if hit(inner, x, y) {
                        self.pane_mouse(pane, m, false);
                    }
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if over_sidebar => {
                self.move_sidebar(if m.kind == MouseEventKind::ScrollUp { -3 } else { 3 });
            }
            _ => {
                if let Some((pane, _, inner)) = self.pane_at(x, y) {
                    if hit(inner, x, y) {
                        self.pane_mouse(pane, m, false);
                    }
                }
            }
        }
    }

    fn pane_at(&self, x: u16, y: u16) -> Option<(PaneId, Rect, Rect)> {
        self.geom.panes.iter().find(|(_, outer, _)| hit(*outer, x, y)).copied()
    }

    fn divider_at(&self, x: u16, y: u16) -> Option<Divider> {
        // Innermost split first, so nested dividers win over their parents.
        self.geom.dividers.iter().rev().find(|d| hit(d.grab, x, y)).cloned()
    }

    /// Screen position -> (row, col) inside a pane's terminal area.
    fn cell_in_pane(&self, pane: PaneId, x: u16, y: u16, clamp: bool) -> Option<(u16, u16)> {
        let (_, _, inner) = self.geom.panes.iter().find(|(id, _, _)| *id == pane)?;
        if inner.width == 0 || inner.height == 0 {
            return None;
        }
        if clamp {
            let cx = x.clamp(inner.x, inner.right() - 1);
            let cy = y.clamp(inner.y, inner.bottom() - 1);
            Some((cy - inner.y, cx - inner.x))
        } else if hit(*inner, x, y) {
            Some((y - inner.y, x - inner.x))
        } else {
            None
        }
    }

    /// Send a mouse event to the application running in the pane, if it has
    /// asked for mouse reporting. Returns whether it was delivered.
    fn forward_mouse(&mut self, pane: PaneId, m: MouseEvent, clamp: bool) -> bool {
        let Some((row, col)) = self.cell_in_pane(pane, m.column, m.row, clamp) else { return false };
        let Some(PaneKind::Term(s)) = self.panes.get_mut(&pane) else { return false };
        let screen = s.parser.screen();
        let bytes = keys::encode_mouse(
            m.kind,
            m.modifiers,
            col,
            row,
            screen.mouse_protocol_mode(),
            screen.mouse_protocol_encoding(),
        );
        match bytes {
            Some(bytes) => {
                s.write(&bytes);
                true
            }
            None => false,
        }
    }

    fn pane_mouse(&mut self, pane: PaneId, m: MouseEvent, double: bool) {
        let (x, y) = (m.column, m.row);
        if matches!(self.panes.get(&pane), Some(PaneKind::Files(_))) {
            return self.files_mouse(pane, m, double);
        }
        let Some(PaneKind::Term(s)) = self.panes.get(&pane) else { return };
        let wants_mouse = s.parser.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None
            && s.is_alive()
            && !m.modifiers.contains(KeyModifiers::SHIFT);
        if wants_mouse {
            if self.forward_mouse(pane, m, false) && m.kind == MouseEventKind::Down(MouseButton::Left) {
                self.drag = Some(Drag::Forward { pane });
            }
            return;
        }
        if matches!(m.kind, MouseEventKind::Down(MouseButton::Right | MouseButton::Middle)) {
            // Like a plain terminal window: right / middle click pastes.
            // (With the built-in clipboard off this is the last text selected
            // in Alis: the system clipboard belongs to the terminal.)
            if self.wsl_route() {
                // Fetched in the background; arrives as `AppEvent::Paste`.
                crate::clip::paste(self.events.clone());
            } else {
                let text = self.clipboard_text();
                self.paste_text(text);
            }
            return;
        }
        let alternate = s.parser.screen().alternate_screen();
        let app_cursor = s.parser.screen().application_cursor();
        let cell = self.cell_in_pane(pane, x, y, false);
        let Some(PaneKind::Term(s)) = self.panes.get_mut(&pane) else { return };
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((row, col)) = cell {
                    s.selection = Some(Selection { start: (row, col), end: (row, col) });
                    self.drag = Some(Drag::Select { pane });
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = m.kind == MouseEventKind::ScrollUp;
                if alternate && s.is_alive() {
                    // Full-screen apps without mouse support: scroll = arrows.
                    let code = if up { KeyCode::Up } else { KeyCode::Down };
                    let bytes = keys::encode_key(KeyEvent::new(code, KeyModifiers::NONE), app_cursor);
                    for _ in 0..3 {
                        s.write(&bytes);
                    }
                } else {
                    s.scroll(if up { 3 } else { -3 });
                }
            }
            _ => {}
        }
    }

    fn files_mouse(&mut self, pane: PaneId, m: MouseEvent, double: bool) {
        let (x, y) = (m.column, m.row);
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            let header =
                self.geom.file_headers.iter().find(|(p, _, _, r)| *p == pane && hit(*r, x, y)).copied();
            if let Some((_, which, key, _)) = header {
                if let Some(b) = self.browser(pane) {
                    b.active = which;
                    b.panel_mut().set_sort(key);
                }
                return;
            }
            // Clicking the path in a panel's title asks where to go.
            let title = self.geom.file_titles.iter().find(|(p, _, r)| *p == pane && hit(*r, x, y)).copied();
            if let Some((_, which, _)) = title {
                if let Some(b) = self.browser(pane) {
                    b.active = which;
                }
                return self.files_key(pane, KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
            }
        }
        let Some((_, which, rect)) =
            self.geom.files.iter().find(|(p, _, r)| *p == pane && hit(*r, x, y)).copied()
        else {
            return;
        };
        let Some(b) = self.browser(pane) else { return };
        // Only a click makes a side the active one. The pointer merely
        // passing over the other side must not redirect copy / delete.
        if matches!(m.kind, MouseEventKind::Down(_)) {
            b.active = which;
        }
        // The wheel scrolls the side under the pointer, active or not.
        if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) {
            let hovered = match which {
                Which::Local => &mut b.local,
                Which::Remote => &mut b.remote,
            };
            return hovered.move_sel(if m.kind == MouseEventKind::ScrollUp { -3 } else { 3 });
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let panel = b.panel_mut();
                let index = panel.scroll + (y - rect.y) as usize;
                if index < panel.entries.len() {
                    panel.sel = index;
                    if double {
                        b.enter();
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                let panel = b.panel_mut();
                let index = panel.scroll + (y - rect.y) as usize;
                let on_entry = index < panel.entries.len();
                if on_entry {
                    panel.sel = index;
                }
                let ch = KeyCode::Char;
                let mut items = Vec::new();
                if on_entry {
                    items.extend([
                        ("Open folder / copy file", KeyCode::Enter),
                        ("Copy to the other side", ch('c')),
                        ("Rename", ch('r')),
                        ("Delete", ch('d')),
                    ]);
                }
                items.extend([
                    ("Go to directory ...", ch('g')),
                    ("New directory", ch('m')),
                    ("Sort by next column", ch('s')),
                    ("Reverse order", ch('S')),
                    ("Filter ...", ch('/')),
                    ("Show / hide dotfiles", ch('.')),
                    ("Refresh", ch('R')),
                ]);
                self.menu("Files", (x, y), MenuTarget::Files(pane), &items);
            }
            _ => {}
        }
    }

    fn sidebar_click(&mut self, x: u16, y: u16, double: bool) {
        let sb = self.geom.sidebar;
        if x == sb.right().saturating_sub(1) && y > sb.y {
            self.drag = Some(Drag::Sidebar);
            return;
        }
        self.focus = Focus::Sidebar;
        // A click on the search line: type there.
        self.sidebar.filtering = hit(self.geom.sidebar_search, x, y);
        let list = self.geom.sidebar_list;
        if !hit(list, x, y) {
            return;
        }
        let index = self.sidebar.scroll + (y - list.y) as usize;
        let rows = self.rows();
        let Some(row) = rows.get(index) else { return };
        self.sidebar.sel = index;
        // Clicking the arrow of a folder toggles it right away.
        let arrow_x = list.x + (row.depth as u16) * 2;
        if row.is_folder && (double || (x >= arrow_x && x < arrow_x + 2)) {
            let path = row.path.clone();
            self.toggle_folder(&path, None);
        } else if double {
            self.activate_row(Place::NewTab, What::Shell);
        }
    }
}

// ---------------------------------------------------------------------------
// Clipboard, synchronized input, menus, presets, export / import
// ---------------------------------------------------------------------------

impl App {
    fn system_clip(&mut self) -> Option<&mut arboard::Clipboard> {
        if !self.system_clipboard {
            return None;
        }
        if self.clip.is_none() {
            self.clip = arboard::Clipboard::new().ok();
        }
        self.clip.as_mut()
    }

    /// Put text on the clipboard: directly where the OS allows it, and via
    /// OSC 52 so it also arrives when Alis itself runs over SSH.
    pub fn copy(&mut self, text: String) {
        if self.wsl_route() {
            crate::clip::copy(text.clone());
        } else if let Some(clip) = self.system_clip() {
            let _ = clip.set_text(text.clone());
        }
        self.last_copy = text.clone();
        self.clipboard = Some(text);
    }

    /// Built-in clipboard inside WSL without a display to talk to: Windows'
    /// own clipboard is used, through powershell.exe.
    fn wsl_route(&mut self) -> bool {
        self.system_clipboard && self.wsl && self.system_clip().is_none()
    }

    /// Paste clipboard text into the focused pane(s); without any, what was
    /// last selected inside Alis.
    fn paste_text(&mut self, text: String) {
        let text = if text.is_empty() { self.last_copy.clone() } else { text };
        if !text.is_empty() {
            self.paste_into_panes(&text);
        } else if self.system_clipboard {
            self.notify("Nothing to paste: the clipboard is empty");
        } else {
            self.notify(
                "Built-in clipboard is off: paste with your terminal's own shortcut (Shift+Insert, Ctrl+Shift+V ...)",
            );
        }
    }

    fn clipboard_text(&mut self) -> String {
        let system = self.system_clip().and_then(|clip| clip.get_text().ok());
        system.filter(|t| !t.is_empty()).unwrap_or_else(|| self.last_copy.clone())
    }

    /// The panes typed input goes to: the focused one, or every live
    /// terminal of the tab while input is synchronized.
    fn input_targets(&self) -> Vec<PaneId> {
        let Some(tab) = self.tab() else { return Vec::new() };
        if self.synced(tab.focus) {
            tab.root.panes().into_iter().filter(|id| self.synced(*id)).collect()
        } else {
            vec![tab.focus]
        }
    }

    /// Does this pane take part in synchronized input right now?
    pub fn synced(&self, id: PaneId) -> bool {
        self.tab().is_some_and(|t| t.sync && !t.zoomed && t.root.contains(id))
            && matches!(self.panes.get(&id), Some(PaneKind::Term(s)) if s.is_alive())
    }

    /// Send a key press to the focused terminal (or all synchronized ones).
    fn type_key(&mut self, key: KeyEvent) {
        for id in self.input_targets() {
            if let Some(PaneKind::Term(s)) = self.panes.get_mut(&id) {
                if s.is_alive() {
                    let app_cursor = s.parser.screen().application_cursor();
                    s.input(&keys::encode_key(key, app_cursor));
                }
            }
        }
    }

    fn paste_into_panes(&mut self, text: &str) {
        // A pane that is being searched takes it as what to search for.
        if let Some(s) = self.focused_term().filter(|s| s.search.is_some()) {
            let line = text.lines().next().unwrap_or_default();
            let query = s.search.as_ref().map(|search| search.query.clone()).unwrap_or_default() + line;
            s.search_for(query);
            return;
        }
        for id in self.input_targets() {
            if let Some(PaneKind::Term(s)) = self.panes.get_mut(&id) {
                if s.is_alive() {
                    s.paste(text);
                }
            }
        }
    }

    /// Take the colours from the settings.
    fn apply_theme(&mut self) {
        let settings = &self.config.settings;
        let (theme, unknown) = Theme::resolve(&settings.theme, &self.config.themes, &settings.colors);
        self.theme = theme;
        if !unknown.is_empty() {
            self.notify(format!("Settings: cannot use these colours: {}", unknown.join(", ")));
        }
    }

    /// The colours to draw with: those of the theme being edited, or of the
    /// one under the cursor in the list of themes, so that either can be
    /// seen before it is chosen.
    pub fn shown_theme(&self) -> Theme {
        let editor = self.modals.iter().rev().find_map(|m| match m {
            Modal::Theme(editor) => Some(editor.theme),
            _ => None,
        });
        let listed = || match self.modals.last() {
            Some(Modal::Menu(Menu { target: MenuTarget::Themes, sel, .. })) => {
                let name = theme::all_names(&self.config.themes).into_iter().nth(*sel)?;
                Some(Theme::resolve(&name, &self.config.themes, &self.config.settings.colors).0)
            }
            _ => None,
        };
        editor.or_else(listed).unwrap_or(self.theme)
    }

    /// The list of themes: move through it to see them, Enter chooses.
    fn themes_menu(&mut self) {
        let customs = &self.config.themes;
        let names = theme::all_names(customs);
        let mut items: Vec<(String, KeyCode)> = names
            .iter()
            .map(|name| {
                let label = if theme::is_built_in(name) { name.clone() } else { format!("{name}  (yours)") };
                (label, KeyCode::Null)
            })
            .collect();
        items.push(("New theme ...".to_string(), KeyCode::Null));
        let sel = theme::position(&self.config.settings.theme, customs);
        // Out of the way of the connection list, which shows the colours too.
        let at = (self.geom.workspace.x + 2, self.geom.workspace.y + 1);
        self.modals.push(Modal::Menu(Menu {
            title: "Colour theme".to_string(),
            items,
            sel,
            at,
            target: MenuTarget::Themes,
            hint: "e edit  n copy  d remove",
        }));
    }

    /// Open the editor on the theme called `from`: on the theme itself when
    /// it is one of the user's, otherwise - or when `copy` says so - on a
    /// new theme that starts out as a copy of it.
    fn theme_editor(&mut self, from: &str, copy: bool) {
        let customs = &self.config.themes;
        let (colours, _) = Theme::named(from, customs);
        let own = customs.iter().find(|c| c.name.trim().eq_ignore_ascii_case(from.trim()));
        let own = own.filter(|_| !theme::is_built_in(from));
        let base = match own {
            Some(custom) => custom.base.clone(),
            None if theme::is_built_in(from) => from.trim().to_lowercase(),
            None => "default".to_string(),
        };
        let (name, original) = match own {
            Some(custom) if !copy => (custom.name.clone(), Some(custom.name.clone())),
            _ => {
                // A name nobody has yet.
                let taken = theme::all_names(customs);
                let free = |name: &String| !taken.iter().any(|t| t.eq_ignore_ascii_case(name));
                let first = format!("{} copy", from.trim());
                let more = (2..).map(|n| format!("{} copy {n}", from.trim()));
                (std::iter::once(first).chain(more).find(free).unwrap_or_default(), None)
            }
        };
        self.modals.push(Modal::Theme(ThemeEditor {
            before: (name.clone(), colours),
            name,
            original,
            base,
            theme: colours,
            sel: 0,
            scroll: 0,
            input: None,
            error: String::new(),
            copied: None,
        }));
    }

    fn theme_key(&mut self, key: KeyEvent) {
        let Some(Modal::Theme(mut ed)) = self.modals.pop() else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let last = theme::PART_COUNT - 1;
        ed.error.clear();

        // Typing a colour or the name.
        if let Some((what, mut text)) = ed.input.take() {
            match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter if what == EditorInput::Name => match text.trim() {
                    "" => {
                        ed.error = "A theme needs a name".to_string();
                        ed.input = Some((what, text));
                    }
                    name => ed.name = name.to_string(),
                },
                KeyCode::Enter => match theme::parse(&text) {
                    Some(color) => ed.theme.set_color(ed.sel, color),
                    None => {
                        ed.error = format!(
                            "'{}' is no colour. Use #rrggbb, a number from 0 to 255, a name (red, lightblue ...) or default",
                            text.trim()
                        );
                        ed.input = Some((what, text));
                    }
                },
                KeyCode::Backspace => {
                    text.pop();
                    ed.input = Some((what, text));
                }
                KeyCode::Char('u') if ctrl => ed.input = Some((what, String::new())),
                KeyCode::Char(c) if !ctrl => {
                    text.push(c);
                    ed.input = Some((what, text));
                }
                _ => ed.input = Some((what, text)),
            }
            return self.modals.push(Modal::Theme(ed));
        }

        let base = Theme::named(&ed.base, &[]).0;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => ed.sel = ed.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => ed.sel = (ed.sel + 1).min(last),
            KeyCode::PageUp => ed.sel = ed.sel.saturating_sub(10),
            KeyCode::PageDown => ed.sel = (ed.sel + 10).min(last),
            KeyCode::Home => ed.sel = 0,
            KeyCode::End => ed.sel = last,
            KeyCode::Enter => ed.input = Some((EditorInput::Color, String::new())),
            KeyCode::Char('n') => ed.input = Some((EditorInput::Name, ed.name.clone())),
            // A little more or less of red, green or blue.
            KeyCode::Char(c @ ('r' | 'g' | 'b' | 'R' | 'G' | 'B')) => {
                let now = ed.theme.color(ed.sel);
                // (A colour of the terminal's own: start from what it usually is.)
                let palette = ratatui::style::Color::Indexed(ed.sel.saturating_sub(theme::PARTS.len()) as u8);
                let start = match now {
                    Some(color) => theme::rgb_of(color),
                    None => theme::rgb_of(palette),
                };
                let (mut r, mut g, mut b) = start.unwrap_or((128, 128, 128));
                let step = |v: &mut u8| *v = if c.is_lowercase() { v.saturating_add(8) } else { v.saturating_sub(8) };
                match c.to_ascii_lowercase() {
                    'r' => step(&mut r),
                    'g' => step(&mut g),
                    _ => step(&mut b),
                }
                ed.theme.set_color(ed.sel, ratatui::style::Color::Rgb(r, g, b));
            }
            KeyCode::Char('c') => ed.copied = ed.theme.color(ed.sel),
            KeyCode::Char('v') => match ed.copied {
                Some(color) => ed.theme.set_color(ed.sel, color),
                None => ed.error = "Nothing copied yet: c copies the selected colour".to_string(),
            },
            // The terminal's own colour: its text or background, or the
            // colour it has for that number of the panes' sixteen.
            KeyCode::Char('t') => {
                let own = match ed.sel.checked_sub(theme::PARTS.len()) {
                    Some(n) => ratatui::style::Color::Indexed(n as u8),
                    None => ratatui::style::Color::Reset,
                };
                ed.theme.set_color(ed.sel, own);
            }
            // As in the theme this one started from.
            KeyCode::Char('d') | KeyCode::Delete => match base.color(ed.sel) {
                Some(color) => ed.theme.set_color(ed.sel, color),
                None => ed.theme.ansi = None,
            },
            // The panes' sixteen colours: the theme's, or all the terminal's.
            KeyCode::Char('a') => {
                ed.theme.ansi = match ed.theme.ansi {
                    Some(_) => None,
                    None => base.ansi.or_else(|| {
                        Some(std::array::from_fn(|i| ratatui::style::Color::Indexed(i as u8)))
                    }),
                };
            }
            KeyCode::Char('s') | KeyCode::F(2) => {
                return match self.save_theme(&ed) {
                    Ok(()) => {}
                    Err(error) => {
                        ed.error = error;
                        self.modals.push(Modal::Theme(ed));
                    }
                };
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                if ed.changed() {
                    self.modals.push(Modal::Theme(ed));
                    let text = "Leave the editor and lose the changes to this theme?".to_string();
                    self.confirm("Theme not saved", text, ConfirmAction::DiscardTheme);
                }
                return;
            }
            _ => {}
        }
        self.modals.push(Modal::Theme(ed));
    }

    /// Keep the edited theme and switch to it.
    fn save_theme(&mut self, ed: &ThemeEditor) -> Result<(), String> {
        let name = ed.name.trim();
        if theme::is_built_in(name) {
            return Err(format!("'{name}' is a built-in theme: give yours another name (n)"));
        }
        let same = |c: &theme::Custom, other: &str| c.name.trim().eq_ignore_ascii_case(other.trim());
        let original = ed.original.as_deref();
        let themes = &mut self.config.themes;
        if themes.iter().any(|c| same(c, name) && !original.is_some_and(|o| same(c, o))) {
            return Err(format!("There is a theme called '{name}' already: give this one another name (n)"));
        }
        let custom = ed.theme.to_custom(name, &ed.base);
        match original.and_then(|o| themes.iter_mut().find(|c| same(c, o))) {
            Some(slot) => *slot = custom,
            None => themes.push(custom),
        }
        self.config.settings.theme = name.to_string();
        self.save_config();
        self.notify(format!("Theme '{name}' saved"));
        self.apply_theme();
        Ok(())
    }

    /// What the window of the terminal Alis runs in should be called: the
    /// active tab, and which of how many it is.
    pub fn window_title(&self) -> String {
        let Some(tab) = self.tab() else { return "Alis".to_string() };
        let name: String = self.pane_label(tab.focus).chars().filter(|c| !c.is_control()).collect();
        match self.tabs.len() {
            1 => format!("{name} - Alis"),
            n => format!("{name} ({}/{n}) - Alis", self.active_tab + 1),
        }
    }

    // -----------------------------------------------------------------------
    // Stored passwords on show, external programs
    // -----------------------------------------------------------------------

    /// Stored passwords are only handed out - shown, or passed to an
    /// external program - from a vault that has a master password and is
    /// open. Returns whether that is so. When it is not, this says why or
    /// asks for what is missing; `then` is carried on with after an unlock.
    fn secrets_open(&mut self, then: Deferred) -> bool {
        if !self.vault.exists() || self.vault.is_keyfile() {
            let text = if self.vault.exists() {
                "Stored passwords are only shown when a master password protects the vault. \
                 This vault has none: it opens by itself, so anyone at this keyboard could read them.\n\n\
                 Set a master password now?"
            } else {
                "There is no password vault yet, so no password is stored. Stored passwords are only \
                 shown when a master password protects the vault.\n\n\
                 Create the vault and set a master password now?"
            };
            self.modals.push(Modal::Confirm(Confirm {
                title: "A master password is needed".to_string(),
                text: text.to_string(),
                buttons: vec![("Set master password", 'y'), ("Cancel", 'n')],
                sel: 0,
                action: ConfirmAction::SetMaster,
            }));
            false
        } else if !self.vault.is_unlocked() {
            self.ask_unlock(then);
            false
        } else {
            true
        }
    }

    /// Show the password (and key passphrase) stored for a connection.
    fn reveal(&mut self, id: &str) {
        let Some(host) = self.config.find_host(id).cloned() else { return };
        if !self.secrets_open(Deferred::Reveal(id.to_string())) {
            return;
        }
        let Some(secret) = self.vault.get(id).filter(|s| !s.is_empty()).cloned() else {
            return self.notify(format!("No password is stored for '{}'", host.name));
        };
        let mut lines = Vec::new();
        if !secret.password.is_empty() {
            lines.push(format!("Password:  {}", secret.password));
        }
        if !secret.passphrase.is_empty() {
            lines.push(format!("Key passphrase:  {}", secret.passphrase));
        }
        let copy = if secret.password.is_empty() { &secret.passphrase } else { &secret.password };
        self.modals.push(Modal::Confirm(Confirm {
            title: format!("Stored for {}", host.name),
            text: lines.join("\n"),
            buttons: vec![("Copy", 'c'), ("Close", 'n')],
            sel: 1,
            action: ConfirmAction::Secret(Zeroizing::new(copy.clone())),
        }));
    }

    /// The list of external programs, to start one for `host`.
    fn tools_menu(&mut self, host: Option<Host>, at: (u16, u16)) {
        let mut items: Vec<(String, KeyCode)> =
            self.config.tools.iter().map(|t| (t.name.clone(), KeyCode::Null)).collect();
        items.push(("Add a program ...".to_string(), KeyCode::Null));
        let title = match &host {
            Some(h) => format!("Open {} with", h.name),
            None => "External programs".to_string(),
        };
        let hint = if self.config.tools.is_empty() { "" } else { "e edit  d remove" };
        let target = MenuTarget::Tools(host.map(Box::new));
        self.modals.push(Modal::Menu(Menu { title, items, sel: 0, at, target, hint }));
    }

    fn tool_form(&mut self, edit: Option<usize>) {
        let tool = edit.and_then(|i| self.config.tools.get(i).cloned());
        let place = match tool.as_ref().map(|t| t.place) {
            Some(ToolPlace::Split) => 1,
            Some(ToolPlace::Window) => 2,
            _ => 0,
        };
        let places = vec![
            "a new tab (terminal programs)",
            "a split next to the pane",
            "its own window (WinSCP, a browser ...)",
        ];
        let fields = vec![
            Field::text("Name", tool.as_ref().map(|t| t.name.clone()).unwrap_or_default()),
            Field::text("Command", tool.map(|t| t.command).unwrap_or_default()),
            Field::choice("Runs in", places, place),
        ];
        let note = "Command: the program and its arguments; quote what has spaces in it.\n\
                    {host} {port} {user} {name} {target} {key} {password} stand for the connection's.\n\
                    Examples:   ping {host}     https://{host}\n\
                    \"C:\\Program Files (x86)\\WinSCP\\WinSCP.exe\" sftp://{user}:{password}@{host}:{port}/\n\
                    {password} needs a vault with a master password, and other programs of yours can read it \
                    from the command line.";
        let title = if edit.is_some() { "Edit external program" } else { "New external program" };
        self.form(title, note, fields, FormKind::Tool { edit });
    }

    /// Start external program number `index`, for a connection if there is one.
    fn run_tool(&mut self, index: usize, host: Option<Host>) {
        let Some(tool) = self.config.tools.get(index).cloned() else { return };
        if tool.needs_host() && host.is_none() {
            return self.notify(format!("'{}' is for a connection: select one first", tool.name));
        }
        let mut password = Zeroizing::new(String::new());
        if tool.needs_password() {
            if !self.secrets_open(Deferred::Tool { index, host: host.clone() }) {
                return;
            }
            let stored = host.as_ref().and_then(|h| self.vault.get(&h.id));
            *password = stored.map(|s| s.password.clone()).unwrap_or_default();
        }
        let argv = tool.argv(host.as_ref(), &password);
        if tool.place == ToolPlace::Window {
            return match crate::launch::detached(&argv) {
                Ok(()) => self.notify(format!("Started {}", tool.name)),
                Err(e) => self.notify(format!("{}: {e:#}", tool.name)),
            };
        }
        // What the pane shows of the command line: never the password.
        let shown = tool.argv(host.as_ref(), "\u{2022}\u{2022}\u{2022}\u{2022}").into_iter();
        let quoted = shown.map(|arg| if arg.contains(' ') { format!("\"{arg}\"") } else { arg });
        let line = quoted.collect::<Vec<_>>().join(" ");
        let place = match tool.place {
            ToolPlace::Split if self.tab().is_some() => Place::Split(Dir::Horizontal),
            _ => Place::NewTab,
        };
        self.open_program(Program { name: tool.name, argv, line, host }, place);
    }

    fn open_program(&mut self, program: Program, place: Place) {
        let id = self.alloc_id(place);
        let (rows, cols) = self.guess_size();
        let s = Session::program(id, program, rows, cols, &self.config.settings, self.events.clone());
        self.place_pane(id, PaneKind::Term(s), place);
    }

    // -----------------------------------------------------------------------
    // Search in a pane
    // -----------------------------------------------------------------------

    /// Keys of a terminal pane while its search bar is open.
    fn search_key(&mut self, id: PaneId, key: KeyEvent) {
        let Some(PaneKind::Term(s)) = self.panes.get_mut(&id) else { return };
        let Some(query) = s.search.as_ref().map(|search| search.query.clone()) else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let page = s.rows.max(2) as isize - 1;
        let found = match key.code {
            KeyCode::Esc => return s.search_close(),
            KeyCode::Enter | KeyCode::F(3) if shift => s.search_step(false),
            KeyCode::Enter | KeyCode::Up | KeyCode::F(3) => s.search_step(true),
            KeyCode::Down => s.search_step(false),
            KeyCode::PageUp => return s.scroll(page),
            KeyCode::PageDown => return s.scroll(-page),
            KeyCode::Backspace => {
                let mut query = query;
                query.pop();
                s.search_for(query)
            }
            KeyCode::Char('u') if ctrl => s.search_for(String::new()),
            KeyCode::Char(c) if !ctrl => s.search_for(format!("{query}{c}")),
            _ => return,
        };
        if found == Found::Wrapped {
            self.notify("Search went round: there are no more matches in that direction");
        }
    }

    fn show_help(&mut self) {
        self.help_scroll = 0;
        self.modals.push(Modal::Help);
    }

    fn toggle_sidebar(&mut self) {
        if self.sidebar.visible && self.tabs.is_empty() {
            return self.notify("Open a connection first: there is nothing else to show yet");
        }
        self.sidebar.visible = !self.sidebar.visible;
        if !self.sidebar.visible {
            self.focus = Focus::Pane;
        }
    }

    // -----------------------------------------------------------------------
    // Context menus
    // -----------------------------------------------------------------------

    fn menu(&mut self, title: &str, at: (u16, u16), target: MenuTarget, items: &[(&str, KeyCode)]) {
        self.modals.push(Modal::Menu(Menu {
            title: title.to_string(),
            items: items.iter().map(|(label, key)| (label.to_string(), *key)).collect(),
            sel: 0,
            at,
            target,
            hint: "",
        }));
    }

    fn run_menu(&mut self, index: usize) {
        let Some(Modal::Menu(menu)) = self.modals.pop() else { return };
        let Some((_, code)) = menu.items.get(index) else { return };
        let key = KeyEvent::new(*code, KeyModifiers::NONE);
        match menu.target {
            MenuTarget::Sidebar => self.sidebar_key(key),
            MenuTarget::Files(pane) => self.files_key(pane, key),
            MenuTarget::Prefix => self.prefix_command(key),
            MenuTarget::Tools(host) => {
                if index < self.config.tools.len() {
                    self.run_tool(index, host.map(|h| *h));
                } else {
                    self.tool_form(None);
                }
            }
            MenuTarget::Themes => match theme::all_names(&self.config.themes).get(index) {
                Some(name) => {
                    self.config.settings.theme = name.clone();
                    self.save_config();
                    self.notify(format!("Colour theme: {name}"));
                    // (Says so when a colour of the settings cannot be used.)
                    self.apply_theme();
                }
                None => {
                    let from = self.config.settings.theme.clone();
                    self.theme_editor(&from, true);
                }
            },
        }
    }

    fn sidebar_menu(&mut self, x: u16, y: u16) {
        self.focus = Focus::Sidebar;
        self.sidebar.filtering = false;
        let list = self.geom.sidebar_list;
        let index = self.sidebar.scroll + y.saturating_sub(list.y) as usize;
        let row = if hit(list, x, y) { self.rows().into_iter().nth(index) } else { None };
        let ch = KeyCode::Char;
        let Some(row) = row else {
            let items = [
                ("New connection", ch('a')),
                ("New folder", ch('n')),
                ("Import ...", ch('i')),
                ("Export ...", ch('x')),
                ("Local shell", ch('l')),
                ("Search", ch('/')),
                ("Addresses in the list on / off", ch('D')),
                ("Quick view on / off", ch('I')),
                ("External programs ...", ch('o')),
                ("Fold all folders", ch('<')),
                ("Unfold all folders", ch('>')),
                ("Collapse sidebar", ch('b')),
            ];
            return self.menu("Connections", (x, y), MenuTarget::Sidebar, &items);
        };
        self.sidebar.sel = index;
        let items: Vec<(&str, KeyCode)> = if row.is_folder {
            vec![
                ("Fold / unfold", KeyCode::Enter),
                ("Open all in a grid", ch('g')),
                ("New connection here", ch('a')),
                ("New folder", ch('n')),
                ("Edit / move", ch('e')),
                ("Delete", ch('d')),
                ("Export ...", ch('x')),
            ]
        } else if row.is_preset {
            vec![("Open", KeyCode::Enter), ("Edit / move", ch('e')), ("Delete", ch('d'))]
        } else {
            vec![
                ("Connect", KeyCode::Enter),
                ("Connect in split \u{2192}", ch('v')),
                ("Connect in split \u{2193}", ch('s')),
                ("Open 2x2 grid", ch('g')),
                ("SFTP browser", ch('f')),
                ("Transfer with scp", ch('t')),
                ("Open with ...", ch('o')),
                ("Show password", ch('p')),
                ("Edit / move", ch('e')),
                ("Delete", ch('d')),
                ("Export ...", ch('x')),
            ]
        };
        self.menu(&row.name, (x, y), MenuTarget::Sidebar, &items);
    }

    // -----------------------------------------------------------------------
    // Layout presets and grids
    // -----------------------------------------------------------------------

    /// Start whatever was asked for on the command line or in the settings.
    pub fn startup(&mut self, open: Option<&str>) {
        self.apply_theme();
        if let Err(e) = self.vault.auto_unlock() {
            self.notify(format!("Password vault: {e:#}"));
        }
        let name = open.unwrap_or(self.config.settings.startup.as_str()).trim().to_string();
        if self.vault.exists() && !self.vault.is_unlocked() {
            // A vault with a master password: ask for it right away, not in
            // the middle of the first connection. What was to be opened at
            // startup waits for the answer.
            self.ask_unlock(Deferred::Startup(name));
        } else if !name.is_empty() {
            self.open_named(&name);
        }
    }

    /// Open a layout preset, a connection or (as a grid) a folder by name.
    fn open_named(&mut self, name: &str) {
        let find = |kind: u8| {
            self.config.find_path(&|n| match (kind, n) {
                (0, CfgNode::Preset(p)) => p.name.eq_ignore_ascii_case(name),
                (1, CfgNode::Host(h)) => h.name.eq_ignore_ascii_case(name),
                (2, CfgNode::Folder(f)) => f.name.eq_ignore_ascii_case(name),
                _ => false,
            })
        };
        let Some(path) = find(0).or_else(|| find(1)).or_else(|| find(2)) else {
            return self.notify(format!("Nothing named '{name}' to open"));
        };
        match self.config.node(&path).cloned() {
            Some(CfgNode::Preset(preset)) => self.open_preset(&preset),
            Some(CfgNode::Host(host)) => self.open_host(host, Place::NewTab, What::Shell),
            Some(CfgNode::Folder(_)) => {
                let hosts = self.config.hosts_under(&path);
                self.open_grid(hosts);
            }
            None => {}
        }
    }

    /// The saved layout with its hosts looked up; panes whose host is gone
    /// are dropped (their neighbour takes the space).
    fn resolve(&self, node: &PresetNode, missing: &mut usize) -> Option<Plan> {
        match node {
            PresetNode::Pane { host: None, .. } => Some(Plan::Pane { host: None, files: false }),
            PresetNode::Pane { host: Some(id), files } => match self.config.find_host(id) {
                Some(host) => Some(Plan::Pane { host: Some(host.clone()), files: *files }),
                None => {
                    *missing += 1;
                    None
                }
            },
            PresetNode::Split { dir, ratio, a, b } => {
                match (self.resolve(a, missing), self.resolve(b, missing)) {
                    (Some(a), Some(b)) => {
                        Some(Plan::Split { dir: *dir, ratio: *ratio, a: Box::new(a), b: Box::new(b) })
                    }
                    (a, b) => a.or(b),
                }
            }
        }
    }

    pub fn open_preset(&mut self, preset: &Preset) {
        let mut missing = 0;
        let Some(plan) = self.resolve(&preset.layout, &mut missing) else {
            return self.notify(format!("Preset '{}': none of its connections exist any more", preset.name));
        };
        if missing > 0 {
            self.notify(format!(
                "Preset '{}': skipped {missing} pane(s) whose connection was deleted",
                preset.name
            ));
        }
        self.open_plan(plan);
    }

    /// One tab with a session to every host, tiled (4 hosts: 2x2).
    pub fn open_grid(&mut self, hosts: Vec<Host>) {
        const MAX: usize = 16;
        if hosts.is_empty() {
            return self.notify("No connections in this folder");
        }
        if hosts.len() > MAX {
            self.notify(format!("Opening the first {MAX} of {} connections", hosts.len()));
        }
        let hosts: Vec<Host> = hosts.into_iter().take(MAX).collect();
        let slots: Vec<PaneId> = (0..hosts.len() as PaneId).collect();
        if let Some(shape) = layout::grid(&slots) {
            self.open_plan(Plan::from_layout(&shape, &hosts));
        }
    }

    /// Open a whole tab, asking for the master password once if any of its
    /// hosts has a stored secret.
    fn open_plan(&mut self, plan: Plan) {
        if plan.needs_vault() && self.vault.exists() && !self.vault.is_unlocked() {
            self.ask_unlock(Deferred::Plan(plan));
        } else {
            self.open_plan_now(plan);
        }
    }

    fn open_plan_now(&mut self, plan: Plan) {
        let root = self.build_plan(plan);
        let focus = root.panes().first().copied().unwrap_or_default();
        self.tabs.push(Tab { root, focus, zoomed: false, sync: false });
        self.active_tab = self.tabs.len() - 1;
        self.focus = Focus::Pane;
    }

    fn build_plan(&mut self, plan: Plan) -> Node {
        match plan {
            Plan::Pane { host, files } => {
                let id = self.alloc_id(Place::NewTab);
                let kind = match host {
                    Some(host) => self.make_pane(id, &host, if files { What::Files } else { What::Shell }),
                    None => {
                        let (rows, cols) = self.guess_size();
                        let settings = &self.config.settings;
                        PaneKind::Term(Session::local_shell(id, rows, cols, settings, self.events.clone()))
                    }
                };
                self.panes.insert(id, kind);
                Node::Leaf(id)
            }
            Plan::Split { dir, ratio, a, b } => {
                let a = Box::new(self.build_plan(*a));
                let b = Box::new(self.build_plan(*b));
                Node::Split { dir, ratio, a, b }
            }
        }
    }

    /// The active tab as something that can be saved: its split tree, with
    /// every pane reduced to the host it is connected to.
    fn tab_layout(&self, node: &Node) -> PresetNode {
        match node {
            Node::Leaf(id) => {
                let (host, files) = match self.panes.get(id) {
                    Some(PaneKind::Term(s)) => match &s.target {
                        Target::Ssh(h) | Target::Tool(h) => (Some(h.id.clone()), false),
                        Target::Local | Target::Program(_) => (None, false),
                    },
                    Some(PaneKind::Files(b)) => (Some(b.host.id.clone()), true),
                    None => (None, false),
                };
                PresetNode::Pane { host, files }
            }
            Node::Split { dir, ratio, a, b } => PresetNode::Split {
                dir: *dir,
                ratio: *ratio,
                a: Box::new(self.tab_layout(a)),
                b: Box::new(self.tab_layout(b)),
            },
        }
    }

    fn preset_form(&mut self) {
        let Some(tab) = self.tab() else {
            return self.notify("Open the panes you want in the preset first");
        };
        let layout = self.tab_layout(&tab.root);
        self.form(
            "Save layout as preset",
            "Remembers this tab's panes and what each is connected to. Opening the preset \
             from the sidebar rebuilds the tab and connects everything at once.\n\
             An existing preset with the same name is replaced.",
            vec![Field::text("Name", "")],
            FormKind::PresetName { layout },
        );
    }

    // -----------------------------------------------------------------------
    // Vault password
    // -----------------------------------------------------------------------

    fn vault_password(&mut self) {
        if !self.vault.exists() {
            return self.ask_create_vault(Deferred::Nothing);
        }
        if !self.vault.is_unlocked() {
            return self.ask_unlock(Deferred::VaultPassword);
        }
        let note = if self.vault.is_keyfile() {
            "The vault has no master password: it opens by itself, using the key in \
             vault.key (readable only by your user account).\n\
             Enter a master password to require one again."
        } else {
            "Enter a new master password.\n\
             Or leave both fields empty to REMOVE it: Alis then never asks, and the \
             key is kept in vault.key, readable only by your user account."
        };
        self.form(
            "Vault master password",
            note,
            vec![Field::secret("New password", ""), Field::secret("Repeat", "")],
            FormKind::VaultPassword,
        );
    }

    // -----------------------------------------------------------------------
    // Export / import
    // -----------------------------------------------------------------------

    fn export_form(&mut self) {
        let row = self.selected_row();
        let mut scope = vec!["everything".to_string()];
        if let Some(row) = &row {
            scope.push(format!("only '{}'", row.name));
        }
        let fields = vec![
            Field::text("File", "~/alis-export.json"),
            Field::options("Export", scope, 0),
            Field::choice("Passwords", vec!["leave out", "include, encrypted"], 0),
            Field::secret("File password", ""),
            Field::secret("Repeat", ""),
        ];
        self.form(
            "Export connections",
            "Writes a file another Alis user can import (sidebar: i).\n\
             Stored passwords are only included if you say so. They are then encrypted \
             with the file password, which the other person needs to import them.",
            fields,
            FormKind::Export { selected: row.map(|r| r.path) },
        );
    }

    fn export_now(&mut self, job: ExportJob) {
        match self.write_export(&job) {
            Ok(message) => self.notify(message),
            Err(e) => self.notify(format!("Export failed: {e:#}")),
        }
    }

    fn write_export(&self, job: &ExportJob) -> anyhow::Result<String> {
        let mut nodes: Vec<CfgNode> = match &job.selected {
            Some(path) => self.config.node(path).cloned().into_iter().collect(),
            None => self.config.nodes.clone(),
        };
        let mut secrets: HashMap<String, Secret> = HashMap::new();
        let mut hosts = 0;
        config::each_host_mut(&mut nodes, &mut |h| {
            hosts += 1;
            let secret = job.password.as_ref().and_then(|_| self.vault.get(&h.id)).cloned();
            h.has_secret = secret.is_some();
            if let Some(secret) = secret {
                secrets.insert(h.id.clone(), secret);
            }
        });
        let sealed = match &job.password {
            Some(password) => {
                let plain = Zeroizing::new(serde_json::to_vec(&secrets)?);
                Some(vault::seal(password, &plain)?)
            }
            None => None,
        };
        let file = ExportFile { alis_export: 1, nodes, secrets: sealed };
        let path = config::expand_tilde(job.path.trim());
        vault::write_private(&path, serde_json::to_string_pretty(&file)?.as_bytes())?;
        let passwords = match &job.password {
            Some(_) => format!(" and {} encrypted password(s)", secrets.len()),
            None => " (no passwords)".to_string(),
        };
        Ok(format!("Exported {hosts} connection(s){passwords} to {}", path.display()))
    }

    fn import_form(&mut self) {
        let fields = vec![
            Field::choice(
                "Source",
                vec!["Alis export file", "OpenSSH client config", "mRemoteNG (confCons.xml)"],
                0,
            ),
            Field::text("File", ""),
            Field::secret("File password", ""),
        ];
        self.form(
            "Import connections",
            "File: leave empty for ~/alis-export.json, ~/.ssh/config, or mRemoteNG's own \
             confCons.xml in %APPDATA%\\mRemoteNG.\n\
             File password: for Alis exports that include passwords (leave it empty to \
             import the connections without them); for mRemoteNG its master password, if \
             you set one there. mRemoteNG: SSH connections only, with their passwords.",
            fields,
            FormKind::Import,
        );
    }

    /// Read an export (or OpenSSH config) file and add its connections. An
    /// error is shown in the import form.
    fn read_import(&mut self, source: usize, file: &str, password: &str) -> anyhow::Result<()> {
        let (ssh, mremoteng) = (source == 1, source == 2);
        let path = match (file.is_empty(), source) {
            (false, _) => config::expand_tilde(file),
            (true, 1) => config::expand_tilde("~/.ssh/config"),
            (true, 2) => crate::mremoteng::default_file().ok_or_else(|| {
                anyhow!("File: the path of mRemoteNG's confCons.xml (on Windows it is in %APPDATA%\\mRemoteNG)")
            })?,
            (true, _) => config::expand_tilde("~/alis-export.json"),
        };
        let bytes = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if ssh {
            let hosts = config::import_ssh_config(&text);
            if hosts.is_empty() {
                bail!("no hosts found in {}", path.display());
            }
            let nodes = hosts.into_iter().map(CfgNode::Host).collect();
            self.import_now(nodes, HashMap::new(), "ssh config".into(), String::new());
            return Ok(());
        }
        // (An mRemoteNG file is recognised whatever source was chosen.)
        if mremoteng || crate::mremoteng::looks_like(&text) {
            let got = crate::mremoteng::import(&text, password)?;
            let note = got.note();
            self.import_with_vault(got.nodes, got.secrets, "mRemoteNG".into(), note);
            return Ok(());
        }
        let export: ExportFile = serde_json::from_str(&text)
            .map_err(|_| anyhow!("{} is not an Alis export file", path.display()))?;
        if export.alis_export != 1 {
            bail!("this export was written by a newer Alis (format {})", export.alis_export);
        }
        let mut secrets: HashMap<String, Secret> = HashMap::new();
        if let Some(sealed) = export.secrets.as_ref().filter(|_| !password.is_empty()) {
            let plain = vault::unseal(password, sealed).context("file password")?;
            secrets = serde_json::from_slice(&plain).context("the exported passwords are corrupt")?;
        }
        // Fresh ids: importing must never overwrite an existing connection
        // (or its password), not even when the same file is imported twice.
        let mut nodes = export.nodes;
        let ids = config::renew_ids(&mut nodes);
        let secrets: HashMap<String, Secret> = secrets
            .into_iter()
            .filter(|(_, secret)| !secret.is_empty())
            .filter_map(|(old, secret)| ids.get(&old).map(|new| (new.clone(), secret)))
            .collect();
        let name = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.import_with_vault(nodes, secrets, name, String::new());
        Ok(())
    }

    /// Import now, or - when there are passwords to store and the vault is
    /// not open - after unlocking / creating it.
    fn import_with_vault(
        &mut self,
        nodes: Vec<CfgNode>,
        secrets: HashMap<String, Secret>,
        name: String,
        note: String,
    ) {
        if secrets.is_empty() || self.vault.is_unlocked() {
            self.import_now(nodes, secrets, name, note);
        } else {
            let then = Deferred::Import { nodes, secrets, name, note };
            if self.vault.exists() {
                self.ask_unlock(then);
            } else {
                self.ask_create_vault(then);
            }
        }
    }

    /// Add imported nodes as a new top-level folder. Passwords are stored
    /// when the vault is open; otherwise the hosts come in without them.
    fn import_now(
        &mut self,
        mut nodes: Vec<CfgNode>,
        secrets: HashMap<String, Secret>,
        name: String,
        note: String,
    ) {
        let offered = secrets.len();
        let mut stored: HashSet<String> = HashSet::new();
        for (id, secret) in secrets {
            if self.vault.set(&id, secret).is_ok() {
                stored.insert(id);
            }
        }
        let mut hosts = 0;
        config::each_host_mut(&mut nodes, &mut |h| {
            hosts += 1;
            h.has_secret = stored.contains(&h.id);
        });
        let folder = Folder { name: format!("imported: {name}"), expanded: true, children: nodes };
        let path = self.config.insert_in(&[], None, CfgNode::Folder(folder));
        self.save_config();
        self.show_path(&path);
        let mut message = if stored.len() < offered {
            format!("Imported {hosts} connection(s) WITHOUT their passwords (vault not unlocked)")
        } else {
            format!("Imported {hosts} connection(s) and {} password(s)", stored.len())
        };
        if !note.is_empty() {
            message = format!("{message}; {note}");
        }
        self.notify(message);
    }
}
