//! Colour themes.
//!
//! A theme names the colour of every part Alis draws itself. The first one,
//! "default", is the look Alis always had: it takes text and background from
//! the terminal it runs in. The named palettes further down bring their own
//! background, and their own sixteen ANSI colours for what programs in the
//! panes print (these need a terminal with 24-bit colour).
//!
//! Besides these there are the user's own themes (`Custom`), made with the
//! theme editor and kept in config.json: a name, the built-in theme they
//! started from, and their colours.
//!
//! `colors` in the settings overrides single parts of the chosen theme.

use ratatui::style::Color;
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    /// Text and background, of Alis and of the panes.
    pub fg: Color,
    pub bg: Color,
    /// What has the focus: borders, the active tab, the selected row.
    pub accent: Color,
    /// Text on top of `accent`.
    pub on_accent: Color,
    /// The tab bar and the status bar.
    pub bar_bg: Color,
    pub bar_fg: Color,
    /// Brighter text on the bars (the tabs that are not active).
    pub bar_hi: Color,
    /// A selected row or field that does not have the focus.
    pub sel_bg: Color,
    pub sel_fg: Color,
    /// Less important text and borders.
    pub dim: Color,
    /// Between `dim` and normal text.
    pub soft: Color,
    /// Shortcut keys in hints and in the help.
    pub key: Color,
    /// Messages, dialog borders, search text.
    pub notice: Color,
    pub ok: Color,
    pub error: Color,
    /// Pass-through mode, layout presets, symbolic links.
    pub special: Color,
    /// Directories in the file browser.
    pub dir: Color,
    /// Dialogs and menus, and the fields in them.
    pub modal_bg: Color,
    pub field_bg: Color,
    /// The sixteen ANSI colours of the panes; `None` leaves them to the terminal.
    pub ansi: Option<[Color; 16]>,
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const fn palette(hex: [u32; 16]) -> Option<[Color; 16]> {
    let mut out = [Color::Reset; 16];
    let mut i = 0;
    while i < 16 {
        out[i] = rgb(hex[i]);
        i += 1;
    }
    Some(out)
}

const DEFAULT: Theme = Theme {
    fg: Color::Reset,
    bg: Color::Reset,
    accent: Color::Cyan,
    on_accent: Color::Black,
    bar_bg: Color::Indexed(236),
    bar_fg: Color::Gray,
    bar_hi: Color::White,
    sel_bg: Color::Indexed(238),
    sel_fg: Color::White,
    dim: Color::DarkGray,
    soft: Color::Gray,
    key: Color::Yellow,
    notice: Color::Yellow,
    ok: Color::Green,
    error: Color::Red,
    special: Color::Magenta,
    dir: Color::Blue,
    modal_bg: Color::Indexed(234),
    field_bg: Color::Indexed(235),
    ansi: None,
};

/// For a terminal with a light background (which stays the terminal's own).
const LIGHT: Theme = Theme {
    fg: Color::Reset,
    bg: Color::Reset,
    accent: Color::Indexed(25),
    on_accent: Color::Indexed(231),
    bar_bg: Color::Indexed(252),
    bar_fg: Color::Indexed(240),
    bar_hi: Color::Indexed(234),
    sel_bg: Color::Indexed(250),
    sel_fg: Color::Indexed(232),
    dim: Color::Indexed(245),
    soft: Color::Indexed(240),
    key: Color::Indexed(166),
    notice: Color::Indexed(130),
    ok: Color::Indexed(28),
    error: Color::Indexed(160),
    special: Color::Indexed(127),
    dir: Color::Indexed(26),
    modal_bg: Color::Indexed(254),
    field_bg: Color::Indexed(251),
    ansi: None,
};

const SOLARIZED_DARK: Theme = Theme {
    fg: rgb(0x839496),
    bg: rgb(0x002b36),
    accent: rgb(0x268bd2),
    on_accent: rgb(0x002b36),
    bar_bg: rgb(0x073642),
    bar_fg: rgb(0x93a1a1),
    bar_hi: rgb(0xeee8d5),
    sel_bg: rgb(0x1a4b57),
    sel_fg: rgb(0xeee8d5),
    dim: rgb(0x586e75),
    soft: rgb(0x657b83),
    key: rgb(0xb58900),
    notice: rgb(0xcb4b16),
    ok: rgb(0x859900),
    error: rgb(0xdc322f),
    special: rgb(0xd33682),
    dir: rgb(0x268bd2),
    modal_bg: rgb(0x073642),
    field_bg: rgb(0x002b36),
    ansi: palette([
        0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5, 0x586e75, 0xcb4b16,
        0x9bb000, 0xd0a000, 0x4aa3e0, 0x6c71c4, 0x35c0b5, 0xfdf6e3,
    ]),
};

const SOLARIZED_LIGHT: Theme = Theme {
    fg: rgb(0x586e75),
    bg: rgb(0xfdf6e3),
    accent: rgb(0x268bd2),
    on_accent: rgb(0xfdf6e3),
    bar_bg: rgb(0xeee8d5),
    bar_fg: rgb(0x657b83),
    bar_hi: rgb(0x073642),
    sel_bg: rgb(0xdcd5c0),
    sel_fg: rgb(0x073642),
    dim: rgb(0x93a1a1),
    soft: rgb(0x657b83),
    key: rgb(0xcb4b16),
    notice: rgb(0xb58900),
    ok: rgb(0x859900),
    error: rgb(0xdc322f),
    special: rgb(0xd33682),
    dir: rgb(0x268bd2),
    modal_bg: rgb(0xeee8d5),
    field_bg: rgb(0xfdf6e3),
    ansi: palette([
        0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0x93a1a1, 0x586e75, 0xcb4b16,
        0x6c7c00, 0x8a6a00, 0x1f6fa8, 0x6c71c4, 0x1f7d75, 0x657b83,
    ]),
};

const GRUVBOX: Theme = Theme {
    fg: rgb(0xebdbb2),
    bg: rgb(0x282828),
    accent: rgb(0xfe8019),
    on_accent: rgb(0x1d2021),
    bar_bg: rgb(0x3c3836),
    bar_fg: rgb(0xa89984),
    bar_hi: rgb(0xebdbb2),
    sel_bg: rgb(0x504945),
    sel_fg: rgb(0xfbf1c7),
    dim: rgb(0x928374),
    soft: rgb(0xa89984),
    key: rgb(0xfabd2f),
    notice: rgb(0xfabd2f),
    ok: rgb(0xb8bb26),
    error: rgb(0xfb4934),
    special: rgb(0xd3869b),
    dir: rgb(0x83a598),
    modal_bg: rgb(0x1d2021),
    field_bg: rgb(0x32302f),
    ansi: palette([
        0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984, 0x928374, 0xfb4934,
        0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c, 0xebdbb2,
    ]),
};

const NORD: Theme = Theme {
    fg: rgb(0xd8dee9),
    bg: rgb(0x2e3440),
    accent: rgb(0x88c0d0),
    on_accent: rgb(0x2e3440),
    bar_bg: rgb(0x3b4252),
    bar_fg: rgb(0xaab4c8),
    bar_hi: rgb(0xeceff4),
    sel_bg: rgb(0x4c566a),
    sel_fg: rgb(0xeceff4),
    dim: rgb(0x616e88),
    soft: rgb(0x81a1c1),
    key: rgb(0xebcb8b),
    notice: rgb(0xebcb8b),
    ok: rgb(0xa3be8c),
    error: rgb(0xbf616a),
    special: rgb(0xb48ead),
    dir: rgb(0x81a1c1),
    modal_bg: rgb(0x3b4252),
    field_bg: rgb(0x2e3440),
    ansi: palette([
        0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0, 0x4c566a, 0xbf616a,
        0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x8fbcbb, 0xeceff4,
    ]),
};

const DRACULA: Theme = Theme {
    fg: rgb(0xf8f8f2),
    bg: rgb(0x282a36),
    accent: rgb(0xbd93f9),
    on_accent: rgb(0x21222c),
    bar_bg: rgb(0x21222c),
    bar_fg: rgb(0xb4b8cc),
    bar_hi: rgb(0xf8f8f2),
    sel_bg: rgb(0x44475a),
    sel_fg: rgb(0xf8f8f2),
    dim: rgb(0x6272a4),
    soft: rgb(0x9aa0be),
    key: rgb(0xf1fa8c),
    notice: rgb(0xffb86c),
    ok: rgb(0x50fa7b),
    error: rgb(0xff5555),
    special: rgb(0xff79c6),
    dir: rgb(0x8be9fd),
    modal_bg: rgb(0x21222c),
    field_bg: rgb(0x343746),
    ansi: palette([
        0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2, 0x6272a4, 0xff6e6e,
        0x69ff94, 0xffffa5, 0xd6acff, 0xff92df, 0xa4ffff, 0xffffff,
    ]),
};

/// After the TextMate theme of that name: chalk colours on midnight blue.
const BLACKBOARD: Theme = Theme {
    fg: rgb(0xf8f8f8),
    bg: rgb(0x0c1021),
    accent: rgb(0xfbde2d),
    on_accent: rgb(0x0c1021),
    bar_bg: rgb(0x161c38),
    bar_fg: rgb(0xaeaeae),
    bar_hi: rgb(0xf8f8f8),
    sel_bg: rgb(0x253b76),
    sel_fg: rgb(0xffffff),
    dim: rgb(0x6b7394),
    soft: rgb(0xaeaeae),
    key: rgb(0xff6400),
    notice: rgb(0xfbde2d),
    ok: rgb(0x61ce3c),
    error: rgb(0xf0503c),
    special: rgb(0xd8fa3c),
    dir: rgb(0x8da6ce),
    modal_bg: rgb(0x131933),
    field_bg: rgb(0x1e2750),
    ansi: palette([
        0x1b2240, 0xe5493b, 0x61ce3c, 0xfbde2d, 0x5b83d6, 0xc38bd8, 0x53c2c5, 0xd0d0d0, 0x5c6690, 0xff6400,
        0xd8fa3c, 0xfff27a, 0x8da6ce, 0xdcabf0, 0x8be0e2, 0xf8f8f8,
    ]),
};

/// The themes that come with Alis, in the order the settings offer them.
const BUILT_IN: [(&str, Theme); 8] = [
    ("default", DEFAULT),
    ("light", LIGHT),
    ("solarized dark", SOLARIZED_DARK),
    ("solarized light", SOLARIZED_LIGHT),
    ("gruvbox", GRUVBOX),
    ("nord", NORD),
    ("dracula", DRACULA),
    ("blackboard", BLACKBOARD),
];

/// A theme of the user's own, as config.json keeps it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Custom {
    pub name: String,
    /// The built-in theme it started from: parts that `colors` does not
    /// list are taken from there.
    #[serde(default)]
    pub base: String,
    /// Part name -> colour, as in the settings' `colors`.
    #[serde(default)]
    pub colors: BTreeMap<String, String>,
}

/// The parts of a theme with what they are for, in the order the editor
/// lists them. The sixteen colours of the panes follow these.
pub const PARTS: [(&str, &str); 19] = [
    ("fg", "text"),
    ("bg", "background"),
    ("accent", "focused borders, active tab"),
    ("on_accent", "text on the accent colour"),
    ("bar_bg", "tab bar and status line"),
    ("bar_fg", "text on the bars"),
    ("bar_hi", "brighter text on the bars"),
    ("sel_bg", "selected row without focus"),
    ("sel_fg", "text of that row"),
    ("dim", "less important text, borders"),
    ("soft", "between dim and normal text"),
    ("key", "shortcut keys in hints and help"),
    ("notice", "messages, dialog borders"),
    ("ok", "connected, done"),
    ("error", "errors, closed sessions"),
    ("special", "pass-through, presets, links"),
    ("dir", "directories in the file browser"),
    ("modal_bg", "background of dialogs and menus"),
    ("field_bg", "input fields in dialogs"),
];

const ANSI_NAMES: [&str; 16] = [
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "bright black",
    "bright red",
    "bright green",
    "bright yellow",
    "bright blue",
    "bright magenta",
    "bright cyan",
    "bright white",
];

/// How many parts a theme has, the panes' colours included.
pub const PART_COUNT: usize = PARTS.len() + 16;

/// What part number `i` is called in config.json.
pub fn part_name(i: usize) -> String {
    match PARTS.get(i) {
        Some((name, _)) => name.to_string(),
        None => format!("ansi{}", i - PARTS.len()),
    }
}

/// What part number `i` is for.
pub fn part_label(i: usize) -> String {
    match PARTS.get(i) {
        Some((_, label)) => label.to_string(),
        None => format!("in panes: {}", ANSI_NAMES[(i - PARTS.len()).min(15)]),
    }
}

/// A colour the way config.json and the editor write it.
pub fn show(color: Color) -> String {
    match color {
        Color::Reset => "default".to_string(),
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Indexed(n) => n.to_string(),
        named => named.to_string().to_lowercase(),
    }
}

/// A colour as typed: `#rrggbb` (or `rrggbb`, `#rgb`), a number of the
/// 256-colour palette, a name (`red`, `lightblue` ...), or `default` for the
/// colour of the terminal itself.
pub fn parse(text: &str) -> Option<Color> {
    let text = text.trim().to_lowercase();
    if matches!(text.as_str(), "default" | "terminal" | "reset" | "none") {
        return Some(Color::Reset);
    }
    let hex = text.strip_prefix('#').unwrap_or(&text);
    if hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let wide: String = match hex.len() {
            3 if text.starts_with('#') => hex.chars().flat_map(|c| [c, c]).collect(),
            6 => hex.to_string(),
            _ => String::new(),
        };
        if let Ok(value) = u32::from_str_radix(&wide, 16) {
            return Some(rgb(value));
        }
    }
    text.parse::<Color>().ok()
}

/// Red, green and blue of a colour; `None` for the terminal's own, which
/// only the terminal knows. Palette colours are xterm's.
pub fn rgb_of(color: Color) -> Option<(u8, u8, u8)> {
    const BASIC: [u32; 16] = [
        0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, 0x7f7f7f, 0xff0000,
        0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    let index = match color {
        Color::Reset => return None,
        Color::Rgb(r, g, b) => return Some((r, g, b)),
        Color::Indexed(n) => n,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
    };
    Some(match index {
        0..=15 => {
            let hex = BASIC[usize::from(index)];
            ((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
        }
        16..=231 => {
            let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
            let n = index - 16;
            (level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        _ => {
            let gray = 8 + 10 * (index - 232);
            (gray, gray, gray)
        }
    })
}

pub fn is_built_in(name: &str) -> bool {
    BUILT_IN.iter().any(|(n, _)| n.eq_ignore_ascii_case(name.trim()))
}

/// Every theme there is to choose from: the built-in ones, then the user's.
pub fn all_names(customs: &[Custom]) -> Vec<String> {
    let mut names: Vec<String> = BUILT_IN.iter().map(|(name, _)| name.to_string()).collect();
    for custom in customs {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(custom.name.trim())) {
            names.push(custom.name.trim().to_string());
        }
    }
    names
}

/// Position of a theme in `all_names`; an unknown name is the first one.
pub fn position(name: &str, customs: &[Custom]) -> usize {
    all_names(customs).iter().position(|n| n.eq_ignore_ascii_case(name.trim())).unwrap_or(0)
}

#[cfg(test)]
pub fn names() -> Vec<&'static str> {
    BUILT_IN.iter().map(|(name, _)| *name).collect()
}

/// Position of a theme in `names()`; an unknown name is the first one.
pub fn index(name: &str) -> usize {
    let wanted = name.trim();
    BUILT_IN.iter().position(|(n, _)| n.eq_ignore_ascii_case(wanted)).unwrap_or(0)
}

impl Default for Theme {
    fn default() -> Self {
        DEFAULT
    }
}

impl Theme {
    /// The named theme - built in, or one of the user's - with single
    /// colours replaced. Returns the names of colours that could not be
    /// understood along with it.
    pub fn resolve(name: &str, customs: &[Custom], overrides: &BTreeMap<String, String>) -> (Theme, Vec<String>) {
        let (mut theme, mut bad) = Theme::named(name, customs);
        bad.extend(theme.apply(overrides));
        (theme, bad)
    }

    /// The named theme as it is defined, and what of a user's theme could
    /// not be understood. An unknown name is the default theme.
    pub fn named(name: &str, customs: &[Custom]) -> (Theme, Vec<String>) {
        let custom = customs.iter().find(|c| c.name.trim().eq_ignore_ascii_case(name.trim()));
        match custom.filter(|_| !is_built_in(name)) {
            Some(custom) => {
                let mut theme = BUILT_IN[index(&custom.base)].1;
                let bad = theme.apply(&custom.colors);
                (theme, bad)
            }
            None => (BUILT_IN[index(name)].1, Vec::new()),
        }
    }

    /// Replace single colours; returns the names of those that are not parts
    /// of a theme or whose colour cannot be understood.
    fn apply(&mut self, colors: &BTreeMap<String, String>) -> Vec<String> {
        let mut bad = Vec::new();
        for (part, value) in colors {
            match (self.part(part.trim()), parse(value)) {
                (Some(slot), Some(color)) => *slot = color,
                _ => bad.push(part.clone()),
            }
        }
        bad
    }

    /// The colour of part number `i` (see `PARTS`). `None`: a colour of the
    /// panes, which this theme leaves to the terminal.
    pub fn color(&self, i: usize) -> Option<Color> {
        if i >= PARTS.len() && self.ansi.is_none() {
            return None;
        }
        let mut copy = *self;
        copy.part(&part_name(i)).copied()
    }

    pub fn set_color(&mut self, i: usize, color: Color) {
        if let Some(slot) = self.part(&part_name(i)) {
            *slot = color;
        }
    }

    /// This theme written out for config.json, every part of it.
    pub fn to_custom(&self, name: &str, base: &str) -> Custom {
        let parts = (0..PART_COUNT).filter_map(|i| Some((part_name(i), show(self.color(i)?))));
        Custom { name: name.trim().to_string(), base: base.to_string(), colors: parts.collect() }
    }

    /// The colour called `name` in the settings ("ansi0" .. "ansi15" too).
    fn part(&mut self, name: &str) -> Option<&mut Color> {
        let name = name.to_ascii_lowercase().replace('-', "_");
        if let Some(n) = name.strip_prefix("ansi").and_then(|n| n.parse::<usize>().ok()) {
            let fallback: [Color; 16] = std::array::from_fn(|i| Color::Indexed(i as u8));
            return self.ansi.get_or_insert(fallback).get_mut(n);
        }
        Some(match name.as_str() {
            "fg" | "text" => &mut self.fg,
            "bg" | "background" => &mut self.bg,
            "accent" => &mut self.accent,
            "on_accent" => &mut self.on_accent,
            "bar_bg" => &mut self.bar_bg,
            "bar_fg" => &mut self.bar_fg,
            "bar_hi" => &mut self.bar_hi,
            "sel_bg" => &mut self.sel_bg,
            "sel_fg" => &mut self.sel_fg,
            "dim" => &mut self.dim,
            "soft" => &mut self.soft,
            "key" => &mut self.key,
            "notice" => &mut self.notice,
            "ok" => &mut self.ok,
            "error" => &mut self.error,
            "special" => &mut self.special,
            "dir" => &mut self.dir,
            "modal_bg" => &mut self.modal_bg,
            "field_bg" => &mut self.field_bg,
            _ => return None,
        })
    }
}

thread_local! {
    static CURRENT: Cell<Theme> = const { Cell::new(DEFAULT) };
}

/// The theme the screen is being drawn with.
pub fn current() -> Theme {
    CURRENT.with(Cell::get)
}

/// Set by the drawing code at the start of every frame.
pub fn set(theme: Theme) {
    CURRENT.with(|c| c.set(theme));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_by_name_and_single_colours_replaced() {
        assert_eq!(names()[0], "default");
        assert_eq!(index("Nord"), 5);
        assert_eq!(index("no such theme"), 0);
        let none = BTreeMap::new();
        assert_eq!(Theme::resolve("default", &[], &none), (DEFAULT, vec![]));
        assert_eq!(Theme::resolve("dracula", &[], &none).0.bg, rgb(0x282a36));
        assert_eq!(Theme::resolve("Blackboard", &[], &none).0.bg, rgb(0x0c1021));

        let overrides: BTreeMap<String, String> = [
            ("accent", "#ff8800"),
            ("Bar-BG", "17"),
            ("key", "lightgreen"),
            ("ansi4", "#0000ff"),
            ("sidebar", "red"),
            ("dim", "not a colour"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let (theme, bad) = Theme::resolve("default", &[], &overrides);
        assert_eq!(theme.accent, Color::Rgb(0xff, 0x88, 0));
        assert_eq!(theme.bar_bg, Color::Indexed(17));
        assert_eq!(theme.key, Color::LightGreen);
        assert_eq!(theme.ansi.unwrap()[4], Color::Rgb(0, 0, 0xff));
        assert_eq!(theme.ansi.unwrap()[1], Color::Indexed(1), "the others stay the terminal's");
        assert_eq!(theme.dim, DEFAULT.dim);
        assert_eq!(bad, ["dim", "sidebar"]);
    }

    #[test]
    fn colours_as_written_and_typed() {
        // Whatever is written out is understood again.
        let mut all = vec![Color::Reset, Color::Rgb(1, 0x2b, 0xff), Color::Indexed(0), Color::Indexed(255)];
        all.extend((0..16u8).filter_map(|i| format!("{}", Color::Indexed(i)).parse::<Color>().ok()));
        all.extend([Color::Black, Color::Red, Color::Gray, Color::DarkGray, Color::LightBlue, Color::White]);
        for color in all {
            assert_eq!(parse(&show(color)), Some(color), "{}", show(color));
        }
        assert_eq!(show(Color::Rgb(1, 0x2b, 0xff)), "#012bff");
        assert_eq!(show(Color::LightBlue), "lightblue");
        assert_eq!(parse(" #FFaf00 "), Some(Color::Rgb(0xff, 0xaf, 0)));
        assert_eq!(parse("ffaf00"), Some(Color::Rgb(0xff, 0xaf, 0)));
        assert_eq!(parse("#fa0"), Some(Color::Rgb(0xff, 0xaa, 0)));
        assert_eq!(parse("238"), Some(Color::Indexed(238)));
        assert_eq!(parse("Default"), Some(Color::Reset));
        assert_eq!(parse("light green"), Some(Color::LightGreen));
        for bad in ["", "#12", "#12345", "1234567", "256", "chalk", "#ggg"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
        // The palette, in red, green and blue.
        assert_eq!(rgb_of(Color::Reset), None);
        assert_eq!(rgb_of(Color::Rgb(1, 2, 3)), Some((1, 2, 3)));
        assert_eq!(rgb_of(Color::Red), Some((0xcd, 0, 0)));
        assert_eq!(rgb_of(Color::Indexed(15)), Some((255, 255, 255)));
        assert_eq!(rgb_of(Color::Indexed(16)), Some((0, 0, 0)));
        assert_eq!(rgb_of(Color::Indexed(208)), Some((255, 135, 0)));
        assert_eq!(rgb_of(Color::Indexed(231)), Some((255, 255, 255)));
        assert_eq!(rgb_of(Color::Indexed(232)), Some((8, 8, 8)));
        assert_eq!(rgb_of(Color::Indexed(255)), Some((238, 238, 238)));
    }

    #[test]
    fn themes_of_the_users_own() {
        // Every built-in theme survives being written out and read back.
        for (name, theme) in BUILT_IN {
            let custom = theme.to_custom("mine", "default");
            assert_eq!(custom.colors.len(), if theme.ansi.is_some() { PART_COUNT } else { PARTS.len() });
            assert_eq!(Theme::named("mine", &[custom]), (theme, vec![]), "{name}");
        }
        // Parts by number: the nineteen of Alis, then the panes' sixteen.
        assert_eq!((part_name(0), part_name(18), part_name(19), part_name(34)), ("fg".into(), "field_bg".into(), "ansi0".into(), "ansi15".into()));
        assert_eq!(part_label(20), "in panes: red");
        let mut theme = DEFAULT;
        assert_eq!((theme.color(2), theme.color(19)), (Some(Color::Cyan), None));
        theme.set_color(21, Color::Rgb(1, 2, 3));
        assert_eq!(theme.color(21), Some(Color::Rgb(1, 2, 3)));
        assert_eq!(theme.color(19), Some(Color::Indexed(0)), "the rest of the palette stays the terminal's");

        // A theme written by hand: what it leaves out comes from its base.
        let colors = [("accent", "#ff0000"), ("bg", "default"), ("nonsense", "red"), ("dim", "?")];
        let custom = Custom {
            name: "Chalk".into(),
            base: "nord".into(),
            colors: colors.into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        };
        let customs = [custom, Custom { name: "nord".into(), ..Custom::default() }];
        let (theme, bad) = Theme::named("chalk", &customs);
        assert_eq!((theme.accent, theme.bg, theme.fg), (Color::Rgb(255, 0, 0), Color::Reset, NORD.fg));
        assert_eq!(bad, ["dim", "nonsense"]);
        // The lists: built-in ones first; a name of theirs stays theirs.
        assert_eq!(Theme::named("nord", &customs).0, NORD);
        let names = all_names(&customs);
        assert_eq!(names.len(), BUILT_IN.len() + 1);
        assert_eq!(names.last().unwrap(), "Chalk");
        assert_eq!(position("CHALK", &customs), BUILT_IN.len());
        assert_eq!(position("gone", &customs), 0);
        assert!(is_built_in("Blackboard") && !is_built_in("chalk"));
    }
}
