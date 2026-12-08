//! Rendering. Also records the geometry of clickable things in `app.geom`.

use crate::app::{App, Confirm, FieldKind, Focus, Form, Geom, Menu, Modal, PaneKind};
use crate::layout::PaneId;
use crate::session::{Session, Status};
use crate::sftp::{Browser, Panel, SortKey, Which, human_size};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Widget};
use std::time::Duration;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const ACCENT: Color = Color::Cyan;
const BAR_BG: Color = Color::Indexed(236);
const SEL_BG: Color = Color::Indexed(238);

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Cut `text` to at most `width` columns, adding an ellipsis.
fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in text.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Keep the *end* of `text` (useful for paths and input fields).
fn fit_tail(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut rev: Vec<char> = Vec::new();
    let mut w = 0;
    for c in text.chars().rev() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        rev.push(c);
        w += cw;
    }
    rev.push('…');
    rev.into_iter().rev().collect()
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let mut line = String::new();
        for word in raw.split(' ') {
            let mut word = word.to_string();
            // Break words that are longer than a whole line.
            while word.width() > width {
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                let head: String = word.chars().take(width).collect();
                word = word.chars().skip(width).collect();
                lines.push(head);
            }
            if !line.is_empty() && line.width() + 1 + word.width() > width {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(&word);
        }
        lines.push(line);
    }
    lines
}

fn put(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style, max: u16) -> u16 {
    if max == 0 || !buf.area.contains(Position::new(x, y)) {
        return x;
    }
    let (nx, _) = buf.set_stringn(x, y, text, max as usize, style);
    nx
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    if area.width < 20 || area.height < 6 {
        frame.render_widget(Clear, area);
        put(frame.buffer_mut(), 0, 0, "window too small", Style::new(), area.width);
        return;
    }
    app.geom = Geom::default();
    let tabs = Rect::new(area.x, area.y, area.width, 1);
    let status = Rect::new(area.x, area.bottom() - 1, area.width, 1);
    let main = Rect::new(area.x, area.y + 1, area.width, area.height - 2);

    let workspace;
    if app.sidebar.visible {
        let width = app.config.settings.sidebar_width.clamp(14, main.width.saturating_sub(20).max(14));
        let side = Rect::new(main.x, main.y, width.min(main.width), main.height);
        workspace = Rect::new(main.x + side.width, main.y, main.width - side.width, main.height);
        draw_sidebar(frame, app, side);
    } else {
        let strip = Rect::new(main.x, main.y, STRIP_W, main.height);
        workspace = Rect::new(main.x + STRIP_W, main.y, main.width - STRIP_W, main.height);
        draw_sidebar_strip(frame, app, strip);
    }
    draw_tabs(frame, app, tabs);
    draw_workspace(frame, app, workspace);
    draw_status(frame, app, status);
    draw_modal(frame, app, area);
}

/// Width of the collapsed sidebar.
const STRIP_W: u16 = 2;

/// The collapsed sidebar: a thin strip that expands again when clicked.
fn draw_sidebar_strip(frame: &mut Frame, app: &mut App, area: Rect) {
    let buf = frame.buffer_mut();
    buf.set_style(area, Style::new().bg(BAR_BG));
    put(buf, area.x, area.y, "\u{bb}", Style::new().bg(BAR_BG).fg(ACCENT).bold(), area.width);
    for (i, c) in "CONNECTIONS".chars().enumerate() {
        let y = area.y + 2 + i as u16;
        if y >= area.bottom() {
            break;
        }
        put(buf, area.x, y, &c.to_string(), Style::new().bg(BAR_BG).fg(Color::DarkGray), 1);
    }
    app.geom.sidebar_toggle = area;
}

fn prefix_name(app: &App) -> String {
    format!("Ctrl+{}", app.config.settings.prefix_char().to_ascii_uppercase())
}

fn draw_tabs(frame: &mut Frame, app: &mut App, area: Rect) {
    let buf = frame.buffer_mut();
    let bar = Style::new().bg(BAR_BG).fg(Color::Gray);
    buf.set_style(area, bar);

    // Right-aligned indicators.
    let vault = if !app.vault.exists() {
        "vault: none"
    } else if app.vault.is_keyfile() {
        "vault: auto"
    } else if app.vault.is_unlocked() {
        "vault: open"
    } else {
        "vault: locked"
    };
    let mouse = if app.mouse { "mouse: on" } else { "mouse: off" };
    let clip = if app.system_clipboard { "clip: built-in" } else { "clip: terminal" };
    let right = format!(" {vault} │ {mouse} │ {clip} ");
    let right_w = right.width() as u16;
    let mut limit = area.right();
    if area.width > right_w + 30 {
        limit = area.right() - right_w;
        put(buf, limit, area.y, &right, bar, right_w);
    }
    if app.prefix_armed {
        let label = format!(" {} … ", prefix_name(app));
        let w = label.width() as u16;
        if limit > area.x + w {
            limit -= w;
            put(buf, limit, area.y, &label, Style::new().bg(Color::Yellow).fg(Color::Black).bold(), w);
        }
    }

    let mut x = put(buf, area.x, area.y, " Alis ", bar.fg(ACCENT).bold(), area.width);
    for (i, tab) in app.tabs.iter().enumerate() {
        let zoom = match (tab.zoomed, tab.sync) {
            (true, true) => " [Z][SYNC]",
            (true, false) => " [Z]",
            (false, true) => " [SYNC]",
            (false, false) => "",
        };
        let count = tab.root.panes().len();
        let panes = if count > 1 { format!(" ({count})") } else { String::new() };
        let label = format!(" {}:{}{panes}{zoom} ", i + 1, fit(&app.pane_label(tab.focus), 20));
        let w = label.width() as u16;
        if x + w + 4 > limit {
            break;
        }
        let style = if i == app.active_tab {
            Style::new().bg(ACCENT).fg(Color::Black).bold()
        } else {
            bar.fg(Color::White)
        };
        put(buf, x, area.y, &label, style, w);
        app.geom.tabs.push((Rect::new(x, area.y, w, 1), i));
        x += w + 1;
    }
    if x + 3 <= limit {
        put(buf, x, area.y, " + ", bar.fg(Color::Green).bold(), 3);
        app.geom.new_tab = Rect::new(x, area.y, 3, 1);
    }
}

fn draw_sidebar(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Sidebar && app.modals.is_empty();
    let border = if focused { Style::new().fg(ACCENT).bold() } else { dim() };
    let title = if area.width >= 20 { " Connections " } else { " Hosts " };
    let block = Block::bordered().title(title).border_style(border);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    app.geom.sidebar = area;
    // Collapse button in the top border.
    let button = Rect::new(area.right().saturating_sub(4), area.y, 3, 1);
    put(frame.buffer_mut(), button.x, button.y, " \u{ab} ", Style::new().fg(ACCENT).bold(), 3);
    app.geom.sidebar_toggle = button;

    let mut list = inner;
    if (app.sidebar.filtering || !app.sidebar.filter.is_empty()) && list.height > 1 {
        let text = format!("/{}", app.sidebar.filter);
        let style = if app.sidebar.filtering { Style::new().fg(Color::Yellow) } else { dim() };
        let end = put(frame.buffer_mut(), list.x, list.y, &fit_tail(&text, list.width as usize - 1), style, list.width);
        if app.sidebar.filtering && focused {
            frame.set_cursor_position((end.min(list.right() - 1), list.y));
        }
        list.y += 1;
        list.height -= 1;
    }
    app.geom.sidebar_list = list;

    let rows = app.rows();
    let buf = frame.buffer_mut();
    if rows.is_empty() {
        let hint = if app.sidebar.filter.is_empty() {
            "No connections yet.\n\nPress  a  to add one,\nn  for a folder,\ni  to import a file\n(Alis export,\n~/.ssh/config,\nmRemoteNG).\n\nRight-click for\na menu."
        } else {
            "No match."
        };
        for (i, line) in wrap(hint, list.width as usize).iter().enumerate() {
            if (i as u16) < list.height {
                put(buf, list.x, list.y + i as u16, line, dim(), list.width);
            }
        }
        return;
    }

    let height = list.height as usize;
    app.sidebar.sel = app.sidebar.sel.min(rows.len() - 1);
    if app.sidebar.sel < app.sidebar.scroll {
        app.sidebar.scroll = app.sidebar.sel;
    } else if height > 0 && app.sidebar.sel >= app.sidebar.scroll + height {
        app.sidebar.scroll = app.sidebar.sel + 1 - height;
    }
    app.sidebar.scroll = app.sidebar.scroll.min(rows.len().saturating_sub(height));

    for (i, row) in rows.iter().enumerate().skip(app.sidebar.scroll).take(height) {
        let y = list.y + (i - app.sidebar.scroll) as u16;
        let selected = i == app.sidebar.sel;
        let base = if selected && focused {
            Style::new().bg(ACCENT).fg(Color::Black)
        } else if selected {
            Style::new().bg(SEL_BG)
        } else {
            Style::new()
        };
        buf.set_style(Rect::new(list.x, y, list.width, 1), base);
        let mut x = list.x + (row.depth as u16 * 2).min(list.width.saturating_sub(4));
        let left = |x: u16| list.right().saturating_sub(x);
        if row.is_folder {
            let arrow = if row.expanded { "▾ " } else { "▸ " };
            x = put(buf, x, y, arrow, base.fg(if selected && focused { Color::Black } else { Color::Yellow }), left(x));
            put(buf, x, y, &fit(&row.name, left(x) as usize), base.bold(), left(x));
        } else if row.is_preset {
            let icon = base.fg(if selected && focused { Color::Black } else { Color::Magenta });
            x = put(buf, x, y, "\u{25a6} ", icon, left(x));
            x = put(buf, x, y, &fit(&row.name, left(x) as usize), base, left(x));
            if left(x) > 8 {
                let style = if selected && focused { base } else { base.fg(Color::DarkGray) };
                put(buf, x + 1, y, &fit(&row.detail, left(x + 1) as usize), style, left(x + 1));
            }
        } else {
            let active = match app.config.node(&row.path) {
                Some(crate::config::Node::Host(h)) => app.host_active(&h.id),
                _ => false,
            };
            let (dot, color) = if active { ("● ", Color::Green) } else { ("○ ", Color::DarkGray) };
            let dot_style = if selected && focused && !active { base } else { base.fg(color) };
            x = put(buf, x, y, dot, dot_style, left(x));
            x = put(buf, x, y, &fit(&row.name, left(x) as usize), base, left(x));
            if left(x) > 8 && row.detail != row.name {
                let style = if selected && focused { base } else { base.fg(Color::DarkGray) };
                put(buf, x + 1, y, &fit(&row.detail, left(x + 1) as usize), style, left(x + 1));
            }
        }
    }
}

fn draw_workspace(frame: &mut Frame, app: &mut App, area: Rect) {
    app.geom.workspace = area;
    let Some(tab) = app.tabs.get(app.active_tab) else {
        return draw_welcome(frame, app, area);
    };
    let focus = tab.focus;
    let rects = if tab.zoomed {
        vec![(focus, area)]
    } else {
        app.geom.dividers = tab.root.dividers(area);
        tab.root.rects(area)
    };
    for (id, rect) in rects {
        draw_pane(frame, app, id, rect, id == focus);
    }
}

fn draw_welcome(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered().border_style(dim());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let p = prefix_name(app);
    let lines = [
        ("Alis", Style::new().fg(ACCENT).bold()),
        ("terminal connection manager", dim()),
        ("", Style::new()),
        ("Pick a connection on the left and press Enter (or double-click).", Style::new()),
        ("a  add connection      n  new folder      i  import (also mRemoteNG)", Style::new()),
        ("l  local shell         f  SFTP browser    ?  help", Style::new()),
        ("", Style::new()),
    ];
    let buf = frame.buffer_mut();
    let top = inner.y + inner.height.saturating_sub(lines.len() as u16 + 1) / 2;
    for (i, (text, style)) in lines.iter().enumerate() {
        let y = top + i as u16;
        if y >= inner.bottom() {
            break;
        }
        let w = text.width() as u16;
        put(buf, inner.x + inner.width.saturating_sub(w) / 2, y, text, *style, inner.width);
    }
    let last = format!("{p} is the prefix key for panes, tabs and splits ({p} ? shows all keys).");
    let y = top + lines.len() as u16;
    if y < inner.bottom() {
        let w = last.width() as u16;
        put(buf, inner.x + inner.width.saturating_sub(w) / 2, y, &last, dim(), inner.width);
    }
}

fn draw_pane(frame: &mut Frame, app: &mut App, id: PaneId, rect: Rect, tab_focus: bool) {
    if rect.width < 3 || rect.height < 3 {
        return;
    }
    let focused = tab_focus && app.focus == Focus::Pane && app.modals.is_empty();
    let synced = app.synced(id);
    let passthrough = matches!(app.panes.get(&id), Some(PaneKind::Term(s)) if s.passthrough);
    let border = if passthrough && tab_focus && app.focus == Focus::Pane {
        Style::new().fg(Color::Magenta).bold()
    } else if synced && tab_focus && app.focus == Focus::Pane {
        Style::new().fg(Color::LightRed).bold()
    } else if synced {
        Style::new().fg(Color::Red)
    } else if tab_focus && app.focus == Focus::Pane {
        Style::new().fg(ACCENT).bold()
    } else if tab_focus {
        Style::new().fg(Color::Gray)
    } else {
        dim()
    };
    let label = app.pane_label(id);
    let title = match app.panes.get(&id) {
        Some(PaneKind::Term(s)) => {
            let mut t = label;
            if let Some(extra) = s.title.as_deref().filter(|t| !t.is_empty()) {
                t = format!("{t} — {extra}");
            }
            match &s.status {
                Status::Connecting => t.push_str(" (connecting…)"),
                Status::Connected => {}
                Status::Closed(_) => t.push_str(" (closed · Enter reconnects)"),
            }
            let back = s.parser.screen().scrollback();
            if back > 0 {
                t.push_str(&format!(" [scrolled -{back}]"));
            }
            if synced {
                t.push_str(" [SYNC]");
            }
            if s.passthrough {
                let key = app.config.settings.passthrough_fkey();
                t = format!("[PASS-THROUGH \u{b7} F{key} leaves] {t}");
            }
            t
        }
        Some(PaneKind::Files(b)) => match &b.status {
            Status::Connecting => format!("{label} (connecting…)"),
            Status::Connected => label,
            Status::Closed(_) => format!("{label} (closed · R reconnects)"),
        },
        None => label,
    };
    let title = format!(" {} ", fit(&title, rect.width.saturating_sub(4) as usize));
    let block = Block::bordered().border_style(border).title(title);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    app.geom.panes.push((id, rect, inner));

    match app.panes.get_mut(&id) {
        Some(PaneKind::Term(s)) => {
            s.resize(inner.height, inner.width);
            render_term(s, inner, frame.buffer_mut());
            let screen = s.parser.screen();
            if focused && s.is_alive() && !screen.hide_cursor() && screen.scrollback() == 0 {
                let (row, col) = screen.cursor_position();
                if row < inner.height && col < inner.width {
                    frame.set_cursor_position((inner.x + col, inner.y + row));
                }
            }
        }
        Some(PaneKind::Files(b)) => draw_files(frame, b, &mut app.geom, id, inner, focused),
        None => {}
    }
}

fn term_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn render_term(s: &Session, area: Rect, buf: &mut Buffer) {
    let screen = s.parser.screen();
    for row in 0..area.height {
        for col in 0..area.width {
            let Some(target) = buf.cell_mut(Position::new(area.x + col, area.y + row)) else {
                continue;
            };
            target.reset();
            let Some(cell) = screen.cell(row, col) else { continue };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut style = Style::new().fg(term_color(cell.fgcolor())).bg(term_color(cell.bgcolor()));
            let mut mods = Modifier::empty();
            if cell.bold() {
                mods |= Modifier::BOLD;
            }
            if cell.dim() {
                mods |= Modifier::DIM;
            }
            if cell.italic() {
                mods |= Modifier::ITALIC;
            }
            if cell.underline() {
                mods |= Modifier::UNDERLINED;
            }
            let selected = s.selection.is_some_and(|sel| sel.contains(row, col));
            if cell.inverse() != selected {
                mods |= Modifier::REVERSED;
            }
            style = style.add_modifier(mods);
            if cell.has_contents() {
                target.set_symbol(cell.contents());
            }
            target.set_style(style);
        }
    }
}

fn format_time(secs: u64) -> String {
    // Civil-from-days (Howard Hinnant), UTC.
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, rem % 3600 / 60)
}

fn draw_files(frame: &mut Frame, b: &mut Browser, geom: &mut Geom, id: PaneId, area: Rect, focused: bool) {
    if area.height < 5 || area.width < 20 {
        return;
    }
    let panels = Rect::new(area.x, area.y, area.width, area.height - 2);
    let half = panels.width / 2;
    let left = Rect::new(panels.x, panels.y, half, panels.height);
    let right = Rect::new(panels.x + half, panels.y, panels.width - half, panels.height);

    let active = b.active;
    let local_title = if b.local.path.is_empty() { "drives".to_string() } else { b.local.path.clone() };
    let remote_title = if b.remote.path.is_empty() {
        b.host.display()
    } else {
        format!("{}:{}", b.host.host, b.remote.path)
    };
    let sides = [
        (Which::Local, &mut b.local, left, "LOCAL", local_title),
        (Which::Remote, &mut b.remote, right, "REMOTE", remote_title),
    ];
    for (which, panel, rect, tag, title) in sides {
        let (list, headers) = draw_panel(frame, panel, rect, tag, &title, focused && active == which, active == which);
        geom.files.push((id, which, list));
        geom.file_titles.push((id, which, Rect::new(rect.x, rect.y, rect.width, 1)));
        geom.file_headers.extend(headers.into_iter().map(|(key, r)| (id, which, key, r)));
    }

    let buf = frame.buffer_mut();
    let y = area.bottom() - 2;
    if let Some(p) = &b.progress {
        let pct = if p.total == 0 { 100 } else { (p.done * 100 / p.total).min(100) };
        let bar_w = (area.width / 4).clamp(8, 30) as usize;
        let filled = bar_w * pct as usize / 100;
        let arrow = if p.upload { "↑" } else { "↓" };
        let text = format!(
            "{arrow} [{}{}] {pct:>3}%  {}/{}  file {}/{}  {}",
            "█".repeat(filled),
            "░".repeat(bar_w - filled),
            human_size(p.done),
            human_size(p.total),
            p.file,
            p.files,
            p.name
        );
        put(buf, area.x, y, &fit(&text, area.width as usize), Style::new().fg(Color::Green), area.width);
    } else {
        let style = if b.is_error { Style::new().fg(Color::Red) } else { Style::new().fg(Color::Gray) };
        put(buf, area.x, y, &fit(&b.message, area.width as usize), style, area.width);
    }
    // The keys only stand out where they would be taken: in the focused pane.
    let key = if focused { hint_key(Style::new()) } else { dim() };
    put_hints(buf, area.x, y + 1, &FILE_KEYS, key, dim(), area.right());
}

/// The keys of the file browser, as listed under it.
const FILE_KEYS: [(&str, &str); 12] = [
    ("Tab", "side"),
    ("Enter", "open/copy"),
    ("c", "copy\u{2192}other side"),
    ("g", "go to"),
    ("s/S", "sort"),
    ("/", "filter"),
    (".", "dotfiles"),
    ("m", "mkdir"),
    ("r", "rename"),
    ("d", "delete"),
    ("R", "refresh"),
    ("Esc", "cancel"),
];

/// Draws one side of the file browser; returns the clickable list area and
/// the clickable column headers.
fn draw_panel(
    frame: &mut Frame,
    panel: &mut Panel,
    area: Rect,
    tag: &str,
    path: &str,
    focused: bool,
    active: bool,
) -> (Rect, Vec<(SortKey, Rect)>) {
    let border = if focused {
        Style::new().fg(ACCENT)
    } else if active {
        Style::new().fg(Color::Gray)
    } else {
        dim()
    };
    let room = area.width.saturating_sub(tag.len() as u16 + 6) as usize;
    let title = format!(" {tag} {} ", fit_tail(path, room));
    let mut block = Block::bordered().border_style(border).title(title);
    // Bottom border: the filter and what it leaves over.
    let mut footer = String::new();
    if panel.filtering || !panel.filter.is_empty() {
        footer = format!(" /{}  {} of {} ", panel.filter, panel.shown(), panel.total());
    } else if !panel.show_hidden {
        footer = format!(" dotfiles hidden \u{b7} {} of {} ", panel.shown(), panel.total());
    }
    let footer = fit(&footer, area.width.saturating_sub(2) as usize);
    if !footer.is_empty() {
        let style = if panel.filtering { Style::new().fg(Color::Yellow).bold() } else { Style::new().fg(Color::Yellow) };
        block = block.title_bottom(Line::styled(footer, style));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if panel.filtering && focused && area.height > 0 {
        let x = area.x + 3 + panel.filter.width() as u16;
        frame.set_cursor_position((x.min(area.right().saturating_sub(2)), area.bottom() - 1));
    }
    let buf = frame.buffer_mut();
    if inner.height == 0 {
        return (inner, Vec::new());
    }

    // Column header; clicking a column sorts by it.
    let show_date = inner.width >= 46;
    let meta_w: u16 = if show_date { 8 + 1 + 16 } else { 8 };
    let name_w = inner.width.saturating_sub(meta_w + 1);
    let has_meta = inner.width > meta_w + 4;
    let mut headers = Vec::new();
    let mut column = |buf: &mut Buffer, key: SortKey, label: &str, rect: Rect, right_aligned: bool| {
        let current = panel.sort == key;
        // Arrow: the direction the values run in, top to bottom.
        let descending = (key != SortKey::Name) != panel.reverse;
        let arrow = if !current { "" } else if descending { " \u{25be}" } else { " \u{25b4}" };
        let text = format!("{label}{arrow}");
        let style = if current { Style::new().fg(ACCENT).bold() } else { dim() };
        let x = if right_aligned { rect.right().saturating_sub(text.width() as u16).max(rect.x) } else { rect.x };
        put(buf, x, rect.y, &text, style, rect.right().saturating_sub(x));
        headers.push((key, rect));
    };
    column(buf, SortKey::Name, "Name", Rect::new(inner.x, inner.y, name_w, 1), false);
    if has_meta {
        column(buf, SortKey::Size, "Size", Rect::new(inner.right() - meta_w, inner.y, 8, 1), true);
        if show_date {
            column(buf, SortKey::Time, "Modified", Rect::new(inner.right() - 16, inner.y, 16, 1), false);
        }
    }
    let list = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);

    let height = list.height as usize;
    if panel.sel < panel.scroll {
        panel.scroll = panel.sel;
    } else if height > 0 && panel.sel >= panel.scroll + height {
        panel.scroll = panel.sel + 1 - height;
    }
    panel.scroll = panel.scroll.min(panel.entries.len().saturating_sub(height));

    for (i, e) in panel.entries.iter().enumerate().skip(panel.scroll).take(height) {
        let y = list.y + (i - panel.scroll) as u16;
        let selected = i == panel.sel;
        let mut style = if e.is_dir { Style::new().fg(Color::Blue).bold() } else { Style::new() };
        if e.is_link {
            style = style.fg(Color::Magenta);
        }
        if selected && focused {
            style = Style::new().bg(ACCENT).fg(Color::Black);
        } else if selected {
            style = style.bg(SEL_BG);
        }
        buf.set_style(Rect::new(list.x, y, list.width, 1), style);
        let name = if e.is_dir && e.name != ".." { format!("{}/", e.name) } else { e.name.clone() };
        put(buf, list.x, y, &fit(&name, name_w as usize), style, name_w);
        if has_meta {
            let size = if e.is_dir { String::new() } else { human_size(e.size) };
            let mut meta = format!("{size:>8}");
            if show_date {
                meta.push(' ');
                meta.push_str(&e.mtime.map(format_time).unwrap_or_default());
            }
            let meta_style = if selected && focused { style } else { style.fg(Color::DarkGray).remove_modifier(Modifier::BOLD) };
            put(buf, list.right() - meta_w, y, &meta, meta_style, meta_w);
        }
    }
    (list, headers)
}

/// What can follow the prefix key, as (key, what it does), in the order the
/// status bar lists them while the prefix is armed.
const PREFIX_KEYS: [(&str, &str); 20] = [
    ("|", "split right"),
    ("-", "split down"),
    ("arrows", "focus"),
    ("Ctrl+arrows", "resize"),
    ("x", "close"),
    ("z", "zoom"),
    ("S", "sync input"),
    ("W", "save layout"),
    ("y", "clipboard"),
    ("c", "local tab"),
    ("n/p/1-9", "tabs"),
    ("f", "sftp"),
    ("g", "scp"),
    ("r", "reconnect"),
    ("m", "mouse"),
    ("t", "sidebar"),
    ("b", "collapse"),
    (",", "settings"),
    ("?", "help"),
    ("q", "quit"),
];

/// The keys of the sidebar, as the status bar lists them while it has the focus.
const SIDEBAR_KEYS: [(&str, &str); 14] = [
    ("Enter", "connect"),
    ("v/s", "split"),
    ("g", "grid"),
    ("f", "sftp"),
    ("a", "add"),
    ("n", "folder"),
    ("e", "edit"),
    ("d", "delete"),
    ("/", "filter"),
    ("i", "import"),
    ("x", "export"),
    ("b", "collapse"),
    ("?", "help"),
    ("q", "quit"),
];

/// The prefix keys worth knowing first: what the status bar lists while a
/// pane has the focus and nothing is going on.
const IDLE_KEYS: [(&str, &str); 8] = [
    ("| -", "split"),
    ("arrows", "focus"),
    ("x", "close"),
    ("z", "zoom"),
    ("S", "sync"),
    ("f", "sftp"),
    ("t", "sidebar"),
    ("?", "help"),
];

/// How a key looks in a row of hints.
fn hint_key(base: Style) -> Style {
    base.fg(Color::Yellow).bold()
}

/// Key hints in a row up to column `right`, the keys picked out in the `key`
/// style. A hint that does not fit whole is left out; an ellipsis marks the cut.
/// A hint without a key is plain text, and is shortened rather than left out.
fn put_hints(buf: &mut Buffer, mut x: u16, y: u16, hints: &[(&str, &str)], key: Style, text: Style, right: u16) {
    for (i, (name, what)) in hints.iter().enumerate() {
        let gap = if i == 0 { 0 } else { 2 };
        let lead = if name.is_empty() { 0 } else { name.width() + 1 };
        let width = gap + (lead + what.width()) as u16;
        // Unless it is the last one, keep room to say that more would follow.
        let reserve = if i + 1 == hints.len() { 0 } else { 2 };
        if x + width + reserve > right {
            let room = right.saturating_sub(x + gap);
            if name.is_empty() && room > 4 {
                put(buf, x + gap, y, &fit(what, room as usize), text, room);
                return;
            }
            let mark = if i == 0 { "\u{2026}" } else { " \u{2026}" };
            put(buf, x, y, mark, text, right.saturating_sub(x));
            return;
        }
        x += gap;
        if !name.is_empty() {
            x = put(buf, x, y, name, key, right - x) + 1;
        }
        x = put(buf, x, y, what, text, right - x);
    }
}

fn draw_status(frame: &mut Frame, app: &mut App, area: Rect) {
    let buf = frame.buffer_mut();
    let bar = Style::new().bg(BAR_BG).fg(Color::Gray);
    buf.set_style(area, bar);
    if app.status.as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(5)) {
        app.status = None;
    }
    if app.prefix_armed {
        // Shown even over a message: this is the moment the keys are looked for.
        put_hints(buf, area.x + 1, area.y, &PREFIX_KEYS, hint_key(bar), bar, area.right() - 1);
        return;
    }
    if let Some((text, _)) = &app.status {
        put(buf, area.x + 1, area.y, &fit(text, area.width as usize - 2), bar.fg(Color::Yellow), area.width - 1);
        return;
    }
    let p = prefix_name(app);
    if app.focus == Focus::Sidebar {
        let hints: Vec<(&str, &str)> = if app.sidebar.filtering {
            vec![("", "type to filter"), ("Enter", "keep"), ("Esc", "clear")]
        } else {
            let more = [(p.as_str(), "prefix"), ("right-click", "menu")];
            SIDEBAR_KEYS.iter().chain(&more).copied().collect()
        };
        put_hints(buf, area.x + 1, area.y, &hints, hint_key(bar), bar, area.right() - 1);
        return;
    }
    let fkey = app.config.settings.passthrough_fkey();
    let focused = app.focused_pane().filter(|_| app.focus == Focus::Pane);
    let passthrough =
        focused.is_some_and(|id| matches!(app.panes.get(&id), Some(PaneKind::Term(s)) if s.passthrough));
    let fkey = format!("F{fkey}");
    let (said, sync_off, help);
    let hints: Vec<(&str, &str)> = if passthrough {
        said = format!("PASS-THROUGH: every key goes to this pane, {p} included (tmux, screen ...)");
        vec![("", &said), (&fkey, "returns the keys to Alis")]
    } else if focused.is_some_and(|id| app.synced(id)) {
        (sync_off, help) = (format!("{p} S"), format!("{p} ?"));
        vec![
            ("", "SYNC: typing goes to all terminal panes of this tab"),
            (&sync_off, "turns it off"),
            (&help, "help"),
            (&fkey, "pass-through"),
        ]
    } else {
        // First what follows the prefix, then what works as it is.
        let before = [(p.as_str(), "then:")];
        let after = [
            ("", "\u{2502}"),
            (fkey.as_str(), "pass-through (nested tmux)"),
            ("wheel", "scrollback"),
            ("drag", "copy"),
            ("right-click", "paste"),
        ];
        before.iter().chain(&IDLE_KEYS).chain(&after).copied().collect()
    };
    put_hints(buf, area.x + 1, area.y, &hints, hint_key(bar), bar, area.right() - 1);
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width.saturating_sub(2)).max(10);
    let h = height.min(area.height.saturating_sub(2)).max(3);
    Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h)
}

fn modal_block(frame: &mut Frame, rect: Rect, title: &str) -> Rect {
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_style(Style::new().fg(Color::Yellow))
        .title(format!(" {} ", fit(title, rect.width.saturating_sub(4) as usize)))
        .style(Style::new().bg(Color::Indexed(234)));
    let inner = block.inner(rect);
    block.render(rect, frame.buffer_mut());
    Rect::new(inner.x + 1, inner.y, inner.width.saturating_sub(2), inner.height)
}

fn draw_modal(frame: &mut Frame, app: &mut App, area: Rect) {
    let prefix = prefix_name(app);
    let fkey = format!("F{}", app.config.settings.passthrough_fkey());
    let App { modals, geom, help_scroll, .. } = app;
    match modals.last() {
        None => {}
        Some(Modal::Help) => draw_help(frame, geom, area, &prefix, &fkey, help_scroll),
        Some(Modal::Menu(m)) => draw_menu(frame, geom, area, m),
        Some(Modal::Confirm(c)) => draw_confirm(frame, geom, area, c),
        Some(Modal::Form(f)) => draw_form(frame, geom, area, f),
    }
}

fn draw_buttons(buf: &mut Buffer, geom: &mut Geom, inner: Rect, y: u16, labels: &[String], sel: Option<usize>) {
    let total: u16 = labels.iter().map(|l| l.width() as u16 + 2).sum();
    let mut x = inner.x + inner.width.saturating_sub(total) / 2;
    for (i, label) in labels.iter().enumerate() {
        let w = label.width() as u16;
        let style = if sel == Some(i) {
            Style::new().bg(ACCENT).fg(Color::Black).bold()
        } else {
            Style::new().bg(SEL_BG).fg(Color::White)
        };
        put(buf, x, y, label, style, inner.right().saturating_sub(x));
        geom.buttons.push((Rect::new(x, y, w, 1), i));
        x += w + 2;
    }
}

fn draw_menu(frame: &mut Frame, geom: &mut Geom, area: Rect, menu: &Menu) {
    let widest = menu.items.iter().map(|(label, _)| label.width()).max().unwrap_or(0);
    let w = (widest.max(menu.title.width()) as u16 + 4).min(area.width);
    let h = (menu.items.len() as u16 + 2).min(area.height);
    // Open at the click, shifted so that it stays on screen.
    let x = menu.at.0.min(area.right().saturating_sub(w));
    let y = menu.at.1.min(area.bottom().saturating_sub(h));
    let rect = Rect::new(x, y, w, h);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_style(Style::new().fg(Color::Yellow))
        .title(format!(" {} ", fit(&menu.title, w.saturating_sub(4) as usize)))
        .style(Style::new().bg(Color::Indexed(234)));
    let inner = block.inner(rect);
    block.render(rect, frame.buffer_mut());
    geom.modal = rect;
    let buf = frame.buffer_mut();
    for (i, (label, _)) in menu.items.iter().enumerate() {
        let row = Rect::new(inner.x, inner.y + i as u16, inner.width, 1);
        if row.y >= inner.bottom() {
            break;
        }
        let style = if i == menu.sel { Style::new().bg(ACCENT).fg(Color::Black) } else { Style::new() };
        buf.set_style(row, style);
        put(buf, row.x + 1, row.y, &fit(label, row.width.saturating_sub(1) as usize), style, row.width.saturating_sub(1));
        geom.menu_items.push((row, i));
    }
}

fn draw_confirm(frame: &mut Frame, geom: &mut Geom, area: Rect, c: &Confirm) {
    let width = 64.min(area.width.saturating_sub(4));
    let lines = wrap(&c.text, width as usize - 4);
    let rect = centered(area, width, lines.len() as u16 + 5);
    let inner = modal_block(frame, rect, &c.title);
    geom.modal = rect;
    let buf = frame.buffer_mut();
    for (i, line) in lines.iter().enumerate() {
        let y = inner.y + 1 + i as u16;
        if y + 2 < inner.bottom() + 1 {
            put(buf, inner.x, y, line, Style::new(), inner.width);
        }
    }
    let labels: Vec<String> = c
        .buttons
        .iter()
        .map(|(label, key)| {
            if c.buttons.len() == 1 { format!(" {label} ") } else { format!(" {label} ({key}) ") }
        })
        .collect();
    draw_buttons(buf, geom, inner, inner.bottom() - 1, &labels, Some(c.sel));
}

fn draw_form(frame: &mut Frame, geom: &mut Geom, area: Rect, f: &Form) {
    let width = 72.min(area.width.saturating_sub(4));
    let note = if f.note.is_empty() { Vec::new() } else { wrap(&f.note, width as usize - 4) };
    let note_h = if note.is_empty() { 0 } else { note.len() as u16 + 1 };
    let height = 2 + 1 + note_h + f.fields.len() as u16 + 1 + 1 + 1;
    let rect = centered(area, width, height);
    let inner = modal_block(frame, rect, &f.title);
    geom.modal = rect;

    let mut y = inner.y + 1;
    for line in &note {
        put(frame.buffer_mut(), inner.x, y, line, dim(), inner.width);
        y += 1;
    }
    if !note.is_empty() {
        y += 1;
    }
    let label_w = f.fields.iter().map(|fld| fld.label.width()).max().unwrap_or(0) as u16 + 2;
    let value_x = inner.x + label_w.min(inner.width / 2);
    let value_w = inner.right().saturating_sub(value_x);
    for (i, field) in f.fields.iter().enumerate() {
        if y >= inner.bottom() {
            break;
        }
        let focused = i == f.focus;
        let label_style = if focused { Style::new().fg(ACCENT).bold() } else { Style::new().fg(Color::Gray) };
        put(frame.buffer_mut(), inner.x, y, field.label, label_style, label_w);
        let box_style = if focused { Style::new().bg(SEL_BG).fg(Color::White) } else { Style::new().bg(Color::Indexed(235)) };
        let row = Rect::new(value_x, y, value_w, 1);
        frame.buffer_mut().set_style(row, box_style);
        geom.fields.push((Rect::new(inner.x, y, inner.width, 1), i));
        match &field.kind {
            FieldKind::Choice(options) => {
                let text = format!("◂ {} ▸", options.get(field.choice).map(String::as_str).unwrap_or(""));
                put(frame.buffer_mut(), value_x, y, &text, box_style, value_w);
            }
            kind => {
                let shown = if matches!(kind, FieldKind::Secret) {
                    "•".repeat(field.value.chars().count())
                } else {
                    field.value.clone()
                };
                let shown = fit_tail(&shown, value_w.saturating_sub(1) as usize);
                let end = put(frame.buffer_mut(), value_x, y, &shown, box_style, value_w);
                if focused {
                    frame.set_cursor_position((end.min(inner.right().saturating_sub(1)), y));
                }
            }
        }
        y += 1;
    }
    if !f.error.is_empty() && y < inner.bottom() {
        put(frame.buffer_mut(), inner.x, y, &fit(&f.error, inner.width as usize), Style::new().fg(Color::Red).bold(), inner.width);
    }
    let labels = [" OK (Enter) ".to_string(), " Cancel (Esc) ".to_string()];
    draw_buttons(frame.buffer_mut(), geom, inner, inner.bottom().saturating_sub(1), &labels, None);
}

/// The help. In its text, whatever stands between backticks is a key.
fn draw_help(frame: &mut Frame, geom: &mut Geom, area: Rect, p: &str, k: &str, scroll: &mut usize) {
    let text = format!(
        "PREFIX KEY: `{p}`   (press it, release, then one of the keys below)\n\
         \n\
         Panes        `|`  `%`  `v`    split right (new session to the same host)\n\
         \x20            `-`  `\"`  `s`    split down\n\
         \x20            `arrows` / `h j k l`   move focus      `o`  next pane\n\
         \x20            `Ctrl+arrows`        resize          `z`  zoom / unzoom\n\
         \x20            `x`  close pane      `r`  reconnect a closed pane\n\
         \x20            `S`  synchronize: type into ALL terminal panes of the tab\n\
         Tabs         `c`  new local-shell tab    `n` / `p`  next / previous\n\
         \x20            `1-9`  go to tab            `X`  close tab\n\
         \x20            `W`  save this tab's layout as a preset (shown in the sidebar)\n\
         Files        `f`  SFTP browser for this pane's host, opened in the directory\n\
         \x20               the shell is in (when the shell reports it)\n\
         \x20            `g`  scp through the system binary\n\
         Scrollback   `PgUp` / `[`  page up   (also `Shift+PgUp/PgDn`, mouse wheel)\n\
         Other        `t` / `Tab`  sidebar \u{21c4} pane    `b`  collapse / expand sidebar\n\
         \x20            `m`  mouse mode on/off      `,`  settings\n\
         \x20            `y`  clipboard: built-in / terminal only (OSC 52)\n\
         \x20               terminal only needs a terminal that accepts OSC 52;\n\
         \x20               mintty / wsltty: AllowSetSelection=yes in its config\n\
         \x20            `L`  lock vault             `K`  set / remove master password\n\
         \x20            `q`  quit                   `{p} {p}`  send {p} to the pane\n\
         \n\
         NESTED TMUX  `{k}` toggles pass-through for the focused pane: every key, the\n\
         \x20            prefix included, goes to the pane, so a tmux or screen running\n\
         \x20            in it gets its own {p}. `{k}` again gives the keys back.\n\
         \n\
         SIDEBAR      `Enter` connect in new tab   `v` / `s`  connect in a split\n\
         \x20            `f`  SFTP browser   `F`  SFTP in split   `t`  scp   `l`  local shell\n\
         \x20            `g`  folder: all its hosts in one tiled tab   host: 2x2 grid\n\
         \x20            `a`  add   `n`  new folder   `e`  edit / move   `d`  delete\n\
         \x20            `J` / `K`  reorder   `/`  filter   `\u{2190}/\u{2192}` fold   `<` / `>`  fold all\n\
         \x20            `i`  import   `x`  export   (share with other Alis users)\n\
         \x20               import also reads ~/.ssh/config and mRemoteNG's confCons.xml\n\
         \x20            `b`  collapse the sidebar (or click \u{ab} / the strip)\n\
         \n\
         SFTP         `g`  go to a directory by typing its path (or click the path)\n\
         \x20            `s`  sort by name / size / date   `S`  reverse   `/`  filter\n\
         \x20            `.`  show / hide dotfiles   click a column header to sort\n\
         \n\
         MOUSE        `click`: focus pane, tab or connection   `double-click`: connect\n\
         \x20            `right-click`: paste into a terminal; menu in sidebar / files\n\
         \x20            `drag a border`: resize   `drag in a pane`: select + copy\n\
         \x20            `wheel`: scrollback. Apps that use the mouse (vim, htop, mc)\n\
         \x20            receive it directly; hold `Shift` to select text instead.\n\
         \n\
         `\u{2191}` / `\u{2193}` / `wheel` scroll this help. Any other key closes it."
    );
    let lines: Vec<&str> = text.split('\n').collect();
    let rect = centered(area, 82, lines.len() as u16 + 2);
    let title = format!("Help \u{2500} Alis {} ({})", crate::VERSION, crate::BUILD_DATE);
    let inner = modal_block(frame, rect, &title);
    geom.modal = rect;
    *scroll = (*scroll).min(lines.len().saturating_sub(inner.height as usize));
    let buf = frame.buffer_mut();
    for (i, line) in lines.iter().skip(*scroll).enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.bottom() {
            break;
        }
        // A line that begins a section has its name in front, 13 columns wide.
        let mut head = if line.starts_with(|c: char| c.is_ascii_uppercase()) { 13 } else { 0 };
        let mut x = inner.x;
        for (n, part) in line.split('`').enumerate() {
            let left = |x: u16| inner.right().saturating_sub(x);
            if n % 2 == 1 {
                x = put(buf, x, y, part, hint_key(Style::new()), left(x));
                continue;
            }
            let cut = head.min(part.len());
            let cut = if part.is_char_boundary(cut) { cut } else { 0 };
            let (name, rest) = part.split_at(cut);
            head = 0;
            x = put(buf, x, y, name, Style::new().fg(ACCENT).bold(), left(x));
            x = put(buf, x, y, rest, Style::new(), left(x));
        }
    }
    if *scroll + (inner.height as usize) < lines.len() {
        let more = " \u{2193} more ";
        put(buf, rect.right().saturating_sub(more.width() as u16 + 2), rect.bottom() - 1, more, Style::new().fg(Color::Yellow), more.width() as u16);
    }
}
