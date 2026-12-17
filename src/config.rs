//! Connection tree + settings, persisted as JSON in the platform config dir.

use anyhow::{Context, Result};
use crate::layout::Dir;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// Built-in SSH client (russh).
    #[default]
    Native,
    /// Spawn the platform's `ssh` binary inside a PTY.
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    #[default]
    Password,
    Key,
    Agent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Host {
    pub id: String,
    pub name: String,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub backend: Backend,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default)]
    pub key_path: String,
    /// Extra arguments appended to the `ssh` command line (system backend only).
    #[serde(default)]
    pub extra_args: String,
    #[serde(default)]
    pub description: String,
    /// Non-secret hint: the vault holds a password/passphrase for this host.
    #[serde(default)]
    pub has_secret: bool,
}

fn default_port() -> u16 {
    22
}

impl Host {
    pub fn target(&self) -> String {
        if self.user.is_empty() {
            self.host.clone()
        } else {
            format!("{}@{}", self.user, self.host)
        }
    }

    pub fn display(&self) -> String {
        if self.port == 22 {
            self.target()
        } else {
            format!("{}:{}", self.target(), self.port)
        }
    }

    /// User name to log in with; falls back to the local user name.
    pub fn effective_user(&self) -> String {
        if !self.user.is_empty() {
            return self.user.clone();
        }
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "root".into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Folder {
    pub name: String,
    #[serde(default = "yes")]
    pub expanded: bool,
    #[serde(default)]
    pub children: Vec<Node>,
}

fn yes() -> bool {
    true
}

/// A saved pane layout: opening it builds one tab and connects every pane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub layout: PresetNode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PresetNode {
    Pane {
        /// Host id; `None` is a local shell.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        /// Open the SFTP browser instead of a shell.
        #[serde(default)]
        files: bool,
    },
    Split { dir: Dir, ratio: f32, a: Box<PresetNode>, b: Box<PresetNode> },
}

impl PresetNode {
    /// Host ids referenced by the layout, in pane order.
    #[cfg(test)]
    pub fn hosts(&self) -> Vec<&str> {
        match self {
            PresetNode::Pane { host, .. } => host.as_deref().into_iter().collect(),
            PresetNode::Split { a, b, .. } => {
                let mut v = a.hosts();
                v.extend(b.hosts());
                v
            }
        }
    }

    pub fn pane_count(&self) -> usize {
        match self {
            PresetNode::Pane { .. } => 1,
            PresetNode::Split { a, b, .. } => a.pane_count() + b.pane_count(),
        }
    }

    fn remap(&mut self, ids: &HashMap<String, String>) {
        match self {
            PresetNode::Pane { host: Some(id), .. } => {
                if let Some(new) = ids.get(id.as_str()) {
                    *id = new.clone();
                }
            }
            PresetNode::Pane { .. } => {}
            PresetNode::Split { a, b, .. } => {
                a.remap(ids);
                b.remap(ids);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Node {
    Folder(Folder),
    Host(Host),
    Preset(Preset),
}

/// Run `f` on every host in a subtree.
pub fn each_host_mut(nodes: &mut [Node], f: &mut dyn FnMut(&mut Host)) {
    for node in nodes {
        match node {
            Node::Host(h) => f(h),
            Node::Folder(folder) => each_host_mut(&mut folder.children, f),
            Node::Preset(_) => {}
        }
    }
}

/// Give every host below `nodes` a fresh id (imports must never collide with
/// existing entries) and re-point layout presets. Returns old id -> new id.
pub fn renew_ids(nodes: &mut [Node]) -> HashMap<String, String> {
    let mut ids = HashMap::new();
    each_host_mut(nodes, &mut |h| {
        let new = new_id();
        ids.insert(std::mem::replace(&mut h.id, new.clone()), new);
    });
    fn presets(nodes: &mut [Node], ids: &HashMap<String, String>) {
        for node in nodes {
            match node {
                Node::Preset(p) => p.layout.remap(ids),
                Node::Folder(f) => presets(&mut f.children, ids),
                Node::Host(_) => {}
            }
        }
    }
    presets(nodes, &ids);
    ids
}

/// The file written by "export" and read by "import".
#[derive(Serialize, Deserialize)]
pub struct ExportFile {
    /// Format version; also what identifies the file as an Alis export.
    /// (Exports written before the rename carry the old key.)
    #[serde(alias = "tremote_export")]
    pub alis_export: u32,
    pub nodes: Vec<Node>,
    /// `host id -> secrets`, encrypted with the export password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<crate::vault::Sealed>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Prefix key, tmux style. Format: "ctrl-b", "ctrl-a", "ctrl-g", ...
    pub prefix: String,
    pub ssh_binary: String,
    pub scp_binary: String,
    /// Program for local shell panes; empty = platform default.
    pub shell: String,
    pub scrollback: usize,
    pub sidebar_width: u16,
    pub mouse: bool,
    /// Type the stored password when the system `ssh` binary asks for one.
    pub autofill: bool,
    /// Function key that toggles pass-through mode for the focused pane
    /// (every other key, the prefix included, goes to the pane).
    pub passthrough_key: String,
    /// Name of a layout preset to open when Alis starts.
    pub startup: String,
    /// Built-in clipboard: Alis writes the system clipboard itself. When
    /// off, copied text is only handed to the hosting terminal (OSC 52).
    pub clipboard: bool,
    /// Name of the colour theme (see theme.rs for the ones built in).
    pub theme: String,
    /// Single colours that replace those of the theme: part name -> colour
    /// ("#rrggbb", a colour name, or a number from the 256-colour table).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub colors: BTreeMap<String, String>,
    /// Show "user@host" next to the names in the connection list.
    pub list_details: bool,
    /// Show the selected connection's details under the connection list.
    pub quick_view: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            prefix: "ctrl-b".into(),
            ssh_binary: "ssh".into(),
            scp_binary: "scp".into(),
            shell: String::new(),
            scrollback: 5000,
            sidebar_width: 30,
            mouse: true,
            autofill: true,
            passthrough_key: "f12".into(),
            startup: String::new(),
            clipboard: true,
            theme: "default".into(),
            colors: BTreeMap::new(),
            list_details: true,
            quick_view: true,
        }
    }
}

impl Settings {
    /// The letter of the ctrl-<letter> prefix key.
    pub fn prefix_char(&self) -> char {
        let p = self.prefix.to_ascii_lowercase();
        p.strip_prefix("ctrl-")
            .or_else(|| p.strip_prefix("c-"))
            .or_else(|| p.strip_prefix('^'))
            .and_then(|s| s.chars().next())
            .filter(|c| c.is_ascii_lowercase())
            .unwrap_or('b')
    }

    /// Number of the pass-through function key (F12 unless configured).
    pub fn passthrough_fkey(&self) -> u8 {
        crate::keys::parse_fkey(&self.passthrough_key).unwrap_or(12)
    }
}

/// Where an external program runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ToolPlace {
    /// In a pane of its own, in a new tab (programs that use the terminal).
    #[default]
    Tab,
    /// In a pane next to the focused one.
    Split,
    /// On its own, outside Alis (programs with a window of their own).
    Window,
}

/// An external program that can be started for a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    /// The command line. `{host}`, `{port}`, `{user}`, `{name}`, `{target}`
    /// (user@host), `{key}` (the key file) and `{password}` stand for the
    /// connection's.
    pub command: String,
    #[serde(default)]
    pub place: ToolPlace,
}

/// What can stand in a tool's command line for a part of the connection.
pub const TOOL_PARTS: [&str; 7] = ["{host}", "{port}", "{user}", "{name}", "{target}", "{key}", PASSWORD_PART];
const PASSWORD_PART: &str = "{password}";

/// For an address: everything but letters, digits and `-._~` as %XX.
fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl Tool {
    /// Does the command line refer to a connection at all?
    pub fn needs_host(&self) -> bool {
        TOOL_PARTS.iter().any(|part| self.command.contains(part))
    }

    /// Does it hand the stored password to the program?
    pub fn needs_password(&self) -> bool {
        self.command.contains(PASSWORD_PART)
    }

    /// Program and arguments, the connection's details filled in. A value
    /// with spaces in it stays one argument. In an argument that is an
    /// address ("sftp://{user}:{password}@{host}"), user and password are
    /// written the way addresses need them (%XX for special characters).
    pub fn argv(&self, host: Option<&Host>, password: &str) -> Vec<String> {
        let fill = |arg: String| {
            let Some(h) = host else { return arg };
            let address = arg.contains("://");
            let part = |value: &str| if address { percent_encode(value) } else { value.to_string() };
            arg.replace("{host}", &h.host)
                .replace("{port}", &h.port.to_string())
                .replace("{user}", &part(&h.effective_user()))
                .replace("{name}", &h.name)
                .replace("{target}", &h.target())
                .replace("{key}", &expand_tilde(h.key_path.trim()).to_string_lossy())
                .replace(PASSWORD_PART, &part(password))
        };
        crate::session::pty::split_args(&self.command).into_iter().map(fill).collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub nodes: Vec<Node>,
    /// External programs (see `Tool`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    /// Colour themes of the user's own (see theme.rs); made with the editor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub themes: Vec<crate::theme::Custom>,
    /// Where this config is persisted; `None` keeps it in memory only.
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

/// One visible row of the flattened connection tree.
#[derive(Debug, Clone)]
pub struct Row {
    pub path: Vec<usize>,
    pub depth: usize,
    pub is_folder: bool,
    pub is_preset: bool,
    pub expanded: bool,
    pub name: String,
    pub detail: String,
}

/// What Alis was called before: its settings, vault and exports are still
/// found. These few places are the only ones that know the old name.
const OLD_NAME: &str = "tremote";
const OLD_CONFIG_VAR: &str = "TREMOTE_CONFIG_DIR";

fn chosen_dir() -> Option<PathBuf> {
    ["ALIS_CONFIG_DIR", OLD_CONFIG_VAR].into_iter().find_map(|var| std::env::var_os(var)).map(PathBuf::from)
}

fn default_dir(name: &str) -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", name).map(|p| p.config_dir().to_path_buf())
}

pub fn config_dir() -> PathBuf {
    chosen_dir().or_else(|| default_dir("alis")).unwrap_or_else(|| PathBuf::from(".alis"))
}

/// Settings and vault kept under the old name move to the new place, once.
/// Returns what to tell the user when that happened.
pub fn adopt_old_config() -> Option<String> {
    if chosen_dir().is_some() {
        return None;
    }
    let (old, new) = (default_dir(OLD_NAME)?, default_dir("alis")?);
    adopt(&old, &new).then(|| format!("Settings and vault moved from {} to {}", old.display(), new.display()))
}

fn adopt(old: &std::path::Path, new: &std::path::Path) -> bool {
    if new.exists() || !old.is_dir() {
        return false;
    }
    if let Some(parent) = new.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::rename(old, new).is_err() {
        // Another volume, or the folder is in use: copy the files instead.
        if std::fs::create_dir_all(new).is_err() {
            return false;
        }
        for entry in std::fs::read_dir(old).into_iter().flatten().flatten() {
            if entry.path().is_file() {
                let _ = std::fs::copy(entry.path(), new.join(entry.file_name()));
            }
        }
    }
    // (On Windows the folder sits one level down, in "<name>\\config".)
    if let Some(parent) = old.parent().filter(|p| p.file_name().is_some_and(|n| n == OLD_NAME)) {
        let _ = std::fs::remove_dir(parent);
    }
    true
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = config_dir().join("config.json");
        let mut config = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
        } else {
            Config::default()
        };
        config.file = Some(path);
        Ok(config)
    }

    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.file else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Flatten the tree into visible rows, honoring folder expansion and an
    /// optional search. The search is case-insensitive and every word of it
    /// has to be found: in a connection's name, address, user or
    /// description, or in the name of a preset or folder. What matches is
    /// shown with the folders it is in; a folder that matches is shown with
    /// everything in it.
    pub fn rows(&self, filter: &str) -> Vec<Row> {
        let mut out = Vec::new();
        let filter = filter.to_lowercase();
        let words: Vec<&str> = filter.split_whitespace().collect();
        fn found(words: &[&str], texts: &[&str]) -> bool {
            let texts: Vec<String> = texts.iter().map(|t| t.to_lowercase()).collect();
            words.iter().all(|w| texts.iter().any(|t| t.contains(w)))
        }
        fn matches(node: &Node, words: &[&str]) -> bool {
            match node {
                Node::Host(h) => found(words, &[&h.name, &h.host, &h.user, &h.description, &h.display()]),
                Node::Folder(f) => found(words, &[&f.name]) || f.children.iter().any(|c| matches(c, words)),
                Node::Preset(p) => found(words, &[&p.name]),
            }
        }
        fn walk(nodes: &[Node], path: &mut Vec<usize>, words: &[&str], out: &mut Vec<Row>) {
            let searching = !words.is_empty();
            for (i, node) in nodes.iter().enumerate() {
                if searching && !matches(node, words) {
                    continue;
                }
                path.push(i);
                match node {
                    Node::Folder(f) => {
                        let open = f.expanded || searching;
                        // A folder found by its own name shows all it holds.
                        let words = if searching && found(words, &[&f.name]) { &[][..] } else { words };
                        let filter = words;
                        out.push(Row {
                            path: path.clone(),
                            depth: path.len() - 1,
                            is_folder: true,
                            is_preset: false,
                            expanded: open,
                            name: f.name.clone(),
                            detail: String::new(),
                        });
                        if open {
                            walk(&f.children, path, filter, out);
                        }
                    }
                    Node::Host(h) => out.push(Row {
                        path: path.clone(),
                        depth: path.len() - 1,
                        is_folder: false,
                        is_preset: false,
                        expanded: false,
                        name: h.name.clone(),
                        detail: h.display(),
                    }),
                    Node::Preset(p) => out.push(Row {
                        path: path.clone(),
                        depth: path.len() - 1,
                        is_folder: false,
                        is_preset: true,
                        expanded: false,
                        name: p.name.clone(),
                        detail: format!("{} panes", p.layout.pane_count()),
                    }),
                }
                path.pop();
            }
        }
        walk(&self.nodes, &mut Vec::new(), &words, &mut out);
        out
    }

    pub fn node(&self, path: &[usize]) -> Option<&Node> {
        let (first, rest) = path.split_first()?;
        let mut node = self.nodes.get(*first)?;
        for i in rest {
            match node {
                Node::Folder(f) => node = f.children.get(*i)?,
                _ => return None,
            }
        }
        Some(node)
    }

    pub fn node_mut(&mut self, path: &[usize]) -> Option<&mut Node> {
        let (first, rest) = path.split_first()?;
        let mut node = self.nodes.get_mut(*first)?;
        for i in rest {
            match node {
                Node::Folder(f) => node = f.children.get_mut(*i)?,
                _ => return None,
            }
        }
        Some(node)
    }

    /// The child list a path's *parent* owns (root list for a top-level path).
    fn siblings_mut(&mut self, path: &[usize]) -> Option<&mut Vec<Node>> {
        match path.len() {
            0 => None,
            1 => Some(&mut self.nodes),
            n => match self.node_mut(&path[..n - 1])? {
                Node::Folder(f) => Some(&mut f.children),
                _ => None,
            },
        }
    }

    /// The child list of the folder at `parent` (the root list for `[]`).
    fn children_mut(&mut self, parent: &[usize]) -> Option<&mut Vec<Node>> {
        if parent.is_empty() {
            return Some(&mut self.nodes);
        }
        match self.node_mut(parent)? {
            Node::Folder(f) => Some(&mut f.children),
            _ => None,
        }
    }

    /// Every folder as (path, "Outer / Inner"), in tree order.
    pub fn folders(&self) -> Vec<(Vec<usize>, String)> {
        fn walk(nodes: &[Node], path: &mut Vec<usize>, prefix: &str, out: &mut Vec<(Vec<usize>, String)>) {
            for (i, node) in nodes.iter().enumerate() {
                if let Node::Folder(f) = node {
                    path.push(i);
                    let label = if prefix.is_empty() { f.name.clone() } else { format!("{prefix} / {}", f.name) };
                    out.push((path.clone(), label.clone()));
                    walk(&f.children, path, &label, out);
                    path.pop();
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.nodes, &mut Vec::new(), "", &mut out);
        out
    }

    /// Where a new node goes relative to the selected row: (parent folder,
    /// sibling to follow). `inside` puts it into a selected folder; otherwise
    /// it becomes the next sibling of the selection.
    pub fn spot(&self, selected: Option<&[usize]>, inside: bool) -> (Vec<usize>, Option<usize>) {
        match selected {
            Some(path) if inside && matches!(self.node(path), Some(Node::Folder(_))) => (path.to_vec(), None),
            Some(path) if self.node(path).is_some() => {
                (path[..path.len() - 1].to_vec(), path.last().copied())
            }
            _ => (Vec::new(), None),
        }
    }

    /// Insert `node` into the folder at `parent` (root for `[]`): right after
    /// child number `after`, or at the end. Returns the new node's path.
    pub fn insert_in(&mut self, parent: &[usize], after: Option<usize>, node: Node) -> Vec<usize> {
        let parent: &[usize] = if self.children_mut(parent).is_some() { parent } else { &[] };
        if let Some(Node::Folder(f)) = self.node_mut(parent) {
            f.expanded = true;
        }
        let mut path = parent.to_vec();
        if let Some(list) = self.children_mut(parent) {
            let at = after.map_or(list.len(), |i| (i + 1).min(list.len()));
            list.insert(at, node);
            path.push(at);
        }
        path
    }

    /// Move the node at `from` to the end of the folder at `parent`. Returns
    /// its new path, or `None` when that is impossible (a folder cannot be
    /// moved into itself).
    pub fn move_into(&mut self, from: &[usize], parent: &[usize]) -> Option<Vec<usize>> {
        if from.is_empty() || parent.starts_with(from) {
            return None;
        }
        self.children_mut(parent)?;
        let node = self.remove(from)?;
        // Removing `from` shifted its later siblings (and everything below
        // them) up by one.
        let mut target = parent.to_vec();
        let depth = from.len() - 1;
        if target.len() > depth && target[..depth] == from[..depth] && target[depth] > from[depth] {
            target[depth] -= 1;
        }
        Some(self.insert_in(&target, None, node))
    }

    pub fn set_all_expanded(&mut self, open: bool) {
        fn walk(nodes: &mut [Node], open: bool) {
            for node in nodes {
                if let Node::Folder(f) = node {
                    f.expanded = open;
                    walk(&mut f.children, open);
                }
            }
        }
        walk(&mut self.nodes, open);
    }

    /// The hosts at or below `path`, in tree order.
    pub fn hosts_under(&self, path: &[usize]) -> Vec<Host> {
        fn walk(node: &Node, out: &mut Vec<Host>) {
            match node {
                Node::Host(h) => out.push(h.clone()),
                Node::Folder(f) => f.children.iter().for_each(|c| walk(c, out)),
                Node::Preset(_) => {}
            }
        }
        let mut out = Vec::new();
        if let Some(node) = self.node(path) {
            walk(node, &mut out);
        }
        out
    }

    /// Path of the first node (in tree order) that satisfies `wanted`.
    pub fn find_path(&self, wanted: &dyn Fn(&Node) -> bool) -> Option<Vec<usize>> {
        fn walk(nodes: &[Node], path: &mut Vec<usize>, wanted: &dyn Fn(&Node) -> bool) -> bool {
            for (i, node) in nodes.iter().enumerate() {
                path.push(i);
                if wanted(node) {
                    return true;
                }
                if let Node::Folder(f) = node {
                    if walk(&f.children, path, wanted) {
                        return true;
                    }
                }
                path.pop();
            }
            false
        }
        let mut path = Vec::new();
        walk(&self.nodes, &mut path, wanted).then_some(path)
    }

    pub fn remove(&mut self, path: &[usize]) -> Option<Node> {
        let idx = *path.last()?;
        let list = self.siblings_mut(path)?;
        (idx < list.len()).then(|| list.remove(idx))
    }

    /// Swap a node with its previous/next sibling. Returns the new path.
    pub fn move_node(&mut self, path: &[usize], down: bool) -> Option<Vec<usize>> {
        let idx = *path.last()?;
        let list = self.siblings_mut(path)?;
        let other = if down { idx.checked_add(1)? } else { idx.checked_sub(1)? };
        if other >= list.len() {
            return None;
        }
        list.swap(idx, other);
        let mut p = path.to_vec();
        *p.last_mut()? = other;
        Some(p)
    }

    pub fn find_host(&self, id: &str) -> Option<&Host> {
        fn walk<'a>(nodes: &'a [Node], id: &str) -> Option<&'a Host> {
            nodes.iter().find_map(|n| match n {
                Node::Host(h) if h.id == id => Some(h),
                Node::Folder(f) => walk(&f.children, id),
                _ => None,
            })
        }
        walk(&self.nodes, id)
    }

    /// Every host id below `node` (used to purge vault entries on delete).
    pub fn host_ids(node: &Node) -> Vec<String> {
        match node {
            Node::Host(h) => vec![h.id.clone()],
            Node::Folder(f) => f.children.iter().flat_map(Config::host_ids).collect(),
            Node::Preset(_) => Vec::new(),
        }
    }
}

pub fn new_id() -> String {
    let mut bytes = [0u8; 8];
    rand::fill(&mut bytes[..]);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Expand a leading `~` to the home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix('~') {
        if let Some(home) = home_dir() {
            return home.join(rest.trim_start_matches(['/', '\\']));
        }
    }
    PathBuf::from(path)
}

pub fn home_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf())
}

/// Import `Host` entries from an OpenSSH client config file.
pub fn import_ssh_config(text: &str) -> Vec<Host> {
    let mut hosts: Vec<Host> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k.to_ascii_lowercase(), v.trim().trim_start_matches('=').trim()),
            None => continue,
        };
        let value = value.trim_matches('"');
        if key == "host" {
            current.clear();
            for alias in value.split_whitespace() {
                if alias.contains(['*', '?', '!']) {
                    continue;
                }
                current.push(hosts.len());
                hosts.push(Host {
                    id: new_id(),
                    name: alias.to_string(),
                    host: alias.to_string(),
                    port: 22,
                    user: String::new(),
                    // Imported entries may rely on ProxyJump & co., which only
                    // the real ssh binary understands.
                    backend: Backend::System,
                    auth: Auth::Agent,
                    key_path: String::new(),
                    extra_args: String::new(),
                    description: "imported from ssh config".into(),
                    has_secret: false,
                });
            }
        } else if key == "match" {
            current.clear();
        } else {
            for &i in &current {
                let h = &mut hosts[i];
                match key.as_str() {
                    // Keep the alias as the address so ssh resolves the whole
                    // config block itself; remember the real name for display.
                    "hostname" => h.description = format!("imported ({value})"),
                    "user" => h.user = value.to_string(),
                    "port" => h.port = value.parse().unwrap_or(22),
                    "identityfile" => {
                        h.key_path = value.to_string();
                        h.auth = Auth::Key;
                    }
                    _ => {}
                }
            }
        }
    }
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str, children: Vec<Node>) -> Node {
        Node::Folder(Folder { name: name.into(), expanded: true, children })
    }

    #[test]
    fn tool_command_lines_are_filled_in() {
        let host = Host {
            id: "h".into(),
            name: "web 1".into(),
            host: "10.0.0.5".into(),
            port: 2222,
            user: "ops".into(),
            backend: Backend::Native,
            auth: Auth::Password,
            key_path: String::new(),
            extra_args: String::new(),
            description: String::new(),
            has_secret: true,
        };
        let tool = |command: &str| Tool { name: "t".into(), command: command.into(), place: ToolPlace::Window };
        // A value with a space in it stays one argument; quotes group.
        let t = tool(r#""C:\Program Files\App\app.exe" /title {name} {user}@{host}:{port} {target}"#);
        assert_eq!(
            t.argv(Some(&host), ""),
            [r"C:\Program Files\App\app.exe", "/title", "web 1", "ops@10.0.0.5:2222", "ops@10.0.0.5"]
        );
        assert!(t.needs_host() && !t.needs_password());
        // In an address, user and password are written as addresses need them.
        let t = tool("winscp.exe sftp://{user}:{password}@{host}:{port}/ /rawsettings x={password}");
        assert_eq!(
            t.argv(Some(&host), "p@ss/w:rd 1"),
            ["winscp.exe", "sftp://ops:p%40ss%2Fw%3Ard%201@10.0.0.5:2222/", "/rawsettings", "x=p@ss/w:rd 1"]
        );
        assert!(t.needs_password());
        // Nothing to fill in: no connection needed.
        let t = tool("htop -d 5");
        assert!(!t.needs_host());
        assert_eq!(t.argv(None, ""), ["htop", "-d", "5"]);
        // Programs survive saving and loading; old files without any still load.
        let mut config = Config::default();
        config.tools.push(tool("ping {host}"));
        let back: Config = serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert!(back.tools.len() == 1 && back.tools[0].place == ToolPlace::Window);
        assert!(!serde_json::to_string(&Config::default()).unwrap().contains("tools"));
    }

    fn host(name: &str) -> Node {
        let mut h = import_ssh_config(&format!("Host {name}")).remove(0);
        h.id = format!("id-{name}");
        Node::Host(h)
    }

    fn names(config: &Config) -> Vec<String> {
        config.rows("").iter().map(|r| format!("{}{}", "  ".repeat(r.depth), r.name)).collect()
    }

    #[test]
    fn insert_and_move_between_folders() {
        let mut c = Config { nodes: vec![folder("A", vec![host("a1")]), folder("B", vec![])], ..Default::default() };
        // A sibling right after "A", not inside it.
        let (parent, after) = c.spot(Some(&[0]), false);
        assert_eq!((parent.clone(), after), (vec![], Some(0)));
        assert_eq!(c.insert_in(&parent, after, folder("C", vec![])), vec![1]);
        assert_eq!(names(&c), ["A", "  a1", "C", "B"]);
        // Inside a selected folder when asked to.
        let (parent, after) = c.spot(Some(&[0]), true);
        assert_eq!(c.insert_in(&parent, after, host("a2")), vec![0, 1]);
        // Next to a selected host.
        let (parent, after) = c.spot(Some(&[0, 0]), true);
        assert_eq!(c.insert_in(&parent, after, host("a15")), vec![0, 1]);
        assert_eq!(names(&c), ["A", "  a1", "  a15", "  a2", "C", "B"]);
        assert_eq!(c.folders().iter().map(|f| f.1.as_str()).collect::<Vec<_>>(), ["A", "C", "B"]);

        // Moving "A" into "B": B's index shifts down when A leaves the root.
        assert_eq!(c.move_into(&[0], &[2]), Some(vec![1, 0]));
        assert_eq!(names(&c), ["C", "B", "  A", "    a1", "    a15", "    a2"]);
        assert_eq!(c.folders()[2].1, "B / A");
        // Never into itself or one of its own children.
        assert_eq!(c.move_into(&[1], &[1, 0]), None);
        assert_eq!(c.move_into(&[1], &[1]), None);
        // Back to the top level.
        assert_eq!(c.move_into(&[1, 0, 1], &[]), Some(vec![2]));
        assert_eq!(names(&c), ["C", "B", "  A", "    a1", "    a2", "a15"]);
        assert_eq!(c.hosts_under(&[1]).len(), 2);
    }

    #[test]
    fn presets_survive_json_and_id_renewal() {
        let layout = PresetNode::Split {
            dir: Dir::Horizontal,
            ratio: 0.5,
            a: Box::new(PresetNode::Pane { host: Some("id-web".into()), files: false }),
            b: Box::new(PresetNode::Pane { host: None, files: false }),
        };
        let mut nodes = vec![host("web"), Node::Preset(Preset { name: "pair".into(), layout })];
        let text = serde_json::to_string(&nodes).unwrap();
        assert!(text.contains(r#""type":"preset""#) && text.contains(r#""dir":"horizontal""#));
        nodes = serde_json::from_str(&text).unwrap();
        let ids = renew_ids(&mut nodes);
        let new = &ids["id-web"];
        assert_ne!(new, "id-web");
        let Node::Preset(p) = &nodes[1] else { panic!("expected a preset") };
        assert_eq!(p.layout.hosts(), vec![new.as_str()]);
        assert_eq!(p.layout.pane_count(), 2);
    }

    #[test]
    fn settings_and_exports_from_before_the_rename() {
        let base = std::env::temp_dir().join(format!("alis-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let old = base.join("tremote").join("config");
        let new = base.join("alis").join("config");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("config.json"), "{}").unwrap();
        std::fs::write(old.join("vault.json"), "secret stuff").unwrap();

        assert!(adopt(&old, &new));
        assert_eq!(std::fs::read_to_string(new.join("vault.json")).unwrap(), "secret stuff");
        assert!(new.join("config.json").is_file());
        assert!(!base.join("tremote").exists(), "nothing is left behind under the old name");
        // Only once, and never over settings that are already there.
        assert!(!adopt(&old, &new));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("vault.json"), "older").unwrap();
        assert!(!adopt(&old, &new));
        assert_eq!(std::fs::read_to_string(new.join("vault.json")).unwrap(), "secret stuff");
        let _ = std::fs::remove_dir_all(&base);

        // An export file written under the old name still imports.
        let old_export: ExportFile = serde_json::from_str("{\"tremote_export\": 1, \"nodes\": []}").unwrap();
        assert_eq!(old_export.alis_export, 1);
        let written = serde_json::to_string(&old_export).unwrap();
        assert!(written.contains("alis_export") && !written.contains("tremote"));
    }
}
