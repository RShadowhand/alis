//! The line-drawing character set.
//!
//! Programs built on curses (sngrep, dialog, older mc and htop ...) draw their
//! frames by switching the terminal to the DEC "special graphics" set, in
//! which `q` is a horizontal line, `x` a vertical one, `l` a corner and so
//! on, and sending plain letters. The terminal emulator underneath does not
//! know character sets and would show the letters.
//!
//! So the output passes through here first: this follows which set is
//! selected and replaces the letters by the characters they stand for.
//! Everything else - the switching sequences included - goes on unchanged.

use std::borrow::Cow;

/// What `_` to `~` mean in the special graphics set.
const GRAPHICS: [char; 32] = [
    ' ', '\u{25c6}', '\u{2592}', '\u{2409}', '\u{240c}', '\u{240d}', '\u{240a}', '\u{b0}', // _ ` a b c d e f
    '\u{b1}', '\u{2424}', '\u{240b}', '\u{2518}', '\u{2510}', '\u{250c}', '\u{2514}', '\u{253c}', // g h i j k l m n
    '\u{23ba}', '\u{23bb}', '\u{2500}', '\u{23bc}', '\u{23bd}', '\u{251c}', '\u{2524}', '\u{2534}', // o p q r s t u v
    '\u{252c}', '\u{2502}', '\u{2264}', '\u{2265}', '\u{3c0}', '\u{2260}', '\u{a3}', '\u{b7}', // w x y z { | } ~
];

#[derive(Clone, Copy, Default, PartialEq)]
enum State {
    /// Text.
    #[default]
    Ground,
    /// After ESC.
    Escape,
    /// After ESC and `(` `)` `*` `+`: the next byte names the set for G0..G3.
    Designate(usize),
    /// Another escape sequence with intermediate bytes; ends with its final.
    Intermediate,
    /// A control sequence (ESC [ ...); `true` once it contains a `!`.
    Csi(bool),
    /// A string (window title, clipboard, ...) up to its terminator; `true`
    /// when BEL ends it as well.
    Text(bool),
    /// ESC inside a string: `\` ends the string.
    TextEscape,
}

/// Which character sets the program in a pane has selected.
#[derive(Default)]
pub struct Charsets {
    /// Whether G0..G3 hold the special graphics set.
    graphics: [bool; 4],
    /// The one in use (G0, or G1 after "shift out").
    active: usize,
    state: State,
}

impl Charsets {
    /// The output of a program as it should reach the terminal emulator.
    pub fn translate<'a>(&mut self, data: &'a [u8]) -> Cow<'a, [u8]> {
        // Nothing to do for nearly everything a program ever sends.
        let plain = self.state == State::Ground
            && !self.graphics[self.active]
            && !data.iter().any(|b| matches!(b, 0x1b | 0x0e | 0x0f));
        if plain {
            return Cow::Borrowed(data);
        }
        let mut out = Vec::with_capacity(data.len() + 16);
        for &byte in data {
            match self.step(byte) {
                Some(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                None => out.push(byte),
            }
        }
        Cow::Owned(out)
    }

    /// Takes one byte; returns the character to show in its place, if any.
    fn step(&mut self, byte: u8) -> Option<char> {
        use State::*;
        // These end whatever sequence is under way.
        if matches!(byte, 0x18 | 0x1a) {
            self.state = Ground;
            return None;
        }
        self.state = match self.state {
            Ground => match byte {
                0x1b => Escape,
                0x0e => {
                    self.active = 1;
                    Ground
                }
                0x0f => {
                    self.active = 0;
                    Ground
                }
                0x5f..=0x7e if self.graphics[self.active] => return Some(GRAPHICS[usize::from(byte - 0x5f)]),
                _ => Ground,
            },
            Escape => match byte {
                0x1b => Escape,
                b'(' => Designate(0),
                b')' | b'-' => Designate(1),
                b'*' | b'.' => Designate(2),
                b'+' | b'/' => Designate(3),
                b'[' => Csi(false),
                b']' => Text(true),
                b'P' | b'X' | b'^' | b'_' => Text(false),
                b'n' | b'o' => {
                    self.active = if byte == b'n' { 2 } else { 3 };
                    Ground
                }
                b'c' => {
                    self.reset();
                    Ground
                }
                0x20..=0x2f => Intermediate,
                _ => Ground,
            },
            Designate(set) => match byte {
                0x1b => Escape,
                0x20..=0x2f => Designate(set),
                _ => {
                    self.graphics[set] = byte == b'0';
                    Ground
                }
            },
            Intermediate => match byte {
                0x1b => Escape,
                0x20..=0x2f => Intermediate,
                _ => Ground,
            },
            Csi(bang) => match byte {
                0x1b => Escape,
                0x40..=0x7e => {
                    // "Soft reset" puts the character sets back as well.
                    if bang && byte == b'p' {
                        self.reset();
                    }
                    Ground
                }
                _ => Csi(bang || byte == b'!'),
            },
            Text(bel) => match byte {
                0x1b => TextEscape,
                0x07 if bel => Ground,
                _ => Text(bel),
            },
            TextEscape => match byte {
                b'\\' => Ground,
                // Not a terminator: a new sequence has begun.
                _ => {
                    self.state = Escape;
                    return self.step(byte);
                }
            },
        };
        None
    }

    fn reset(&mut self) {
        self.graphics = [false; 4];
        self.active = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(sets: &mut Charsets, data: &[u8]) -> String {
        String::from_utf8(sets.translate(data).into_owned()).unwrap()
    }

    #[test]
    fn letters_become_lines_while_the_set_is_selected() {
        let mut sets = Charsets::default();
        // The way xterm's terminfo does it: ESC ( 0 ... ESC ( B.
        assert_eq!(text(&mut sets, b"\x1b(0lqwqk\x1b(B lqk"), "\x1b(0\u{250c}\u{2500}\u{252c}\u{2500}\u{2510}\x1b(B lqk");
        assert_eq!(text(&mut sets, b"\x1b(0x x\r\nmqvqj\x1b(B"), "\x1b(0\u{2502} \u{2502}\r\n\u{2514}\u{2500}\u{2534}\u{2500}\u{2518}\x1b(B");
        // The way screen and tmux do it: G1 holds the set, SO / SI switch.
        assert_eq!(text(&mut sets, b"\x1b)0q\x0eq\x0fq"), "\x1b)0q\x0e\u{2500}\x0fq");
        // What needs no work is handed back as it came.
        assert!(matches!(sets.translate(b"plain text, \xc3\xa9"), Cow::Borrowed(_)));
    }

    #[test]
    fn sequences_are_left_alone() {
        let mut sets = Charsets::default();
        // Colours, a cursor move and a window title in the middle of a frame:
        // their letters are not text.
        let frame = b"\x1b(0\x1b[31mq\x1b[2;5Hx\x1b]0;qqq xterm\x07q\x1b]2;x\x1b\\x\x1b(B";
        assert_eq!(
            text(&mut sets, frame),
            "\x1b(0\x1b[31m\u{2500}\x1b[2;5H\u{2502}\x1b]0;qqq xterm\x07\u{2500}\x1b]2;x\x1b\\\u{2502}\x1b(B"
        );
        // Cut anywhere between two reads, the result is the same.
        for cut in 1..frame.len() {
            let mut sets = Charsets::default();
            let whole = text(&mut sets, &frame[..cut]) + &text(&mut sets, &frame[cut..]);
            assert_eq!(whole, text(&mut Charsets::default(), frame), "cut at {cut}");
        }
    }

    #[test]
    fn a_reset_ends_it() {
        let mut sets = Charsets::default();
        assert_eq!(text(&mut sets, b"\x1b(0q\x1bcq"), "\x1b(0\u{2500}\x1bcq");
        assert_eq!(text(&mut sets, b"\x1b)0\x0eq\x1b[!pq"), "\x1b)0\x0e\u{2500}\x1b[!pq");
        // Another set in its place ends it too.
        assert_eq!(text(&mut sets, b"\x1b(0q\x1b(Aq"), "\x1b(0\u{2500}\x1b(Aq");
    }
}
