//! A terminal screen as text, and the keys a harness can send.
//!
//! A [`Screen`] may hold anything a provider TUI renders, including account
//! details, so it never prints itself: its `Debug` shows only its size.
use serde::{Deserialize, Serialize};
use std::fmt;

/// A rendered terminal screen: `rows` lines of at most `cols` characters
/// each (trailing blanks trimmed), and the cursor if known.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Screen {
    cols: u16,
    rows: u16,
    lines: Vec<String>,
    cursor: Option<(u16, u16)>,
}
impl Screen {
    /// A screen of `cols` x `rows` from its lines. Lines past `rows` are
    /// dropped, missing ones are blank, each is cut to `cols` characters
    /// with trailing whitespace trimmed, and control characters become
    /// spaces.
    pub fn new<I, S>(cols: u16, rows: u16, lines: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut lines: Vec<String> = lines
            .into_iter()
            .take(usize::from(rows))
            .map(|line| {
                let cut: String = line
                    .as_ref()
                    .chars()
                    .take(usize::from(cols))
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                cut.trim_end().to_owned()
            })
            .collect();
        lines.resize(usize::from(rows), String::new());
        Self {
            cols,
            rows,
            lines,
            cursor: None,
        }
    }
    /// The same screen with the cursor at (`row`, `col`), zero-based; a
    /// position off the screen is dropped.
    pub fn with_cursor(mut self, row: u16, col: u16) -> Self {
        self.cursor = (row < self.rows && col < self.cols).then_some((row, col));
        self
    }
    pub fn cols(&self) -> u16 {
        self.cols
    }
    pub fn rows(&self) -> u16 {
        self.rows
    }
    /// The cursor as (row, col), zero-based.
    pub fn cursor(&self) -> Option<(u16, u16)> {
        self.cursor
    }
    /// One line, trimmed; none past the last row.
    pub fn line(&self, row: u16) -> Option<&str> {
        self.lines.get(usize::from(row)).map(String::as_str)
    }
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }
    /// The whole screen, lines joined by `\n`.
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
    /// Whether every line is blank.
    pub fn is_blank(&self) -> bool {
        self.lines.iter().all(String::is_empty)
    }
    /// Whether `pattern` matches the screen text (multi-line with `(?m)`).
    pub fn matches(&self, pattern: &regex::Regex) -> bool {
        pattern.is_match(&self.text())
    }
}
impl fmt::Debug for Screen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Screen({}x{}, redacted)", self.cols, self.rows)
    }
}

/// A key a harness sends, named as manifests write it: `Enter`, `Escape`,
/// `Tab`, `BackTab`, `Backspace`, `Space`, `Up`, `Down`, `Left`, `Right`,
/// `Home`, `End`, `PageUp`, `PageDown`, or `Ctrl-<letter>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Enter,
    Escape,
    Tab,
    BackTab,
    Backspace,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    /// Ctrl and a letter; build it with [`Key::ctrl`].
    Ctrl(CtrlLetter),
}
/// The letter of a Ctrl key: always a lowercase ASCII letter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CtrlLetter(u8);
impl CtrlLetter {
    pub fn get(self) -> char {
        char::from(self.0)
    }
}
impl Key {
    /// Ctrl and `letter` (either case); none for anything but an ASCII letter.
    pub fn ctrl(letter: char) -> Option<Self> {
        letter
            .is_ascii_alphabetic()
            .then(|| Key::Ctrl(CtrlLetter(letter.to_ascii_lowercase() as u8)))
    }
}
const NAMED: &[(&str, Key)] = &[
    ("Enter", Key::Enter),
    ("Escape", Key::Escape),
    ("Tab", Key::Tab),
    ("BackTab", Key::BackTab),
    ("Backspace", Key::Backspace),
    ("Space", Key::Space),
    ("Up", Key::Up),
    ("Down", Key::Down),
    ("Left", Key::Left),
    ("Right", Key::Right),
    ("Home", Key::Home),
    ("End", Key::End),
    ("PageUp", Key::PageUp),
    ("PageDown", Key::PageDown),
];

/// A key name no [`Key`] has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnknownKey;
impl fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unknown key name")
    }
}
impl std::error::Error for UnknownKey {}

impl std::str::FromStr for Key {
    type Err = UnknownKey;
    fn from_str(name: &str) -> Result<Self, UnknownKey> {
        if let Some((_, key)) = NAMED.iter().find(|(n, _)| *n == name) {
            return Ok(*key);
        }
        let mut letter = name.strip_prefix("Ctrl-").ok_or(UnknownKey)?.chars();
        match (letter.next(), letter.next()) {
            (Some(c), None) => Key::ctrl(c).ok_or(UnknownKey),
            _ => Err(UnknownKey),
        }
    }
}
impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Key::Ctrl(c) => write!(f, "Ctrl-{}", c.get().to_ascii_uppercase()),
            key => {
                let name = NAMED.iter().find(|(_, k)| k == key).map_or("?", |(n, _)| n);
                f.write_str(name)
            }
        }
    }
}
impl Serialize for Key {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        name.parse()
            .map_err(|_| serde::de::Error::custom(format_args!("unknown key {name:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_is_a_fixed_grid_of_trimmed_lines() {
        let s = Screen::new(10, 3, ["hello  ", "0123456789abc", "x\ty", "dropped"]);
        assert_eq!((s.cols(), s.rows()), (10, 3));
        assert_eq!(s.line(0), Some("hello"));
        assert_eq!(s.line(1), Some("0123456789"));
        assert_eq!(s.line(2), Some("x y"));
        assert_eq!(s.line(3), None);
        assert_eq!(s.text(), "hello\n0123456789\nx y");
        let short = Screen::new(5, 4, ["a"]);
        assert_eq!(short.lines().count(), 4);
        assert!(!short.is_blank());
        assert!(Screen::new(5, 2, [""; 0]).is_blank());
    }

    #[test]
    fn matching_uses_the_whole_text() {
        let s = Screen::new(20, 3, ["Synthetic TUI", "> ", ""]);
        assert!(s.matches(&regex::Regex::new(r"(?m)^\s*>\s*$").unwrap()));
        assert!(!s.matches(&regex::Regex::new("login").unwrap()));
    }

    #[test]
    fn the_cursor_must_be_on_the_screen() {
        let s = Screen::new(10, 3, ["a"]);
        assert_eq!(s.clone().with_cursor(2, 9).cursor(), Some((2, 9)));
        assert_eq!(s.clone().with_cursor(3, 0).cursor(), None);
        assert_eq!(s.with_cursor(0, 10).cursor(), None);
    }

    #[test]
    fn debug_never_shows_the_screen() {
        let s = Screen::new(30, 2, ["synthetic account text"]);
        let shown = format!("{s:?}");
        assert_eq!(shown, "Screen(30x2, redacted)");
    }

    #[test]
    fn keys_round_trip_by_name() {
        for (name, key) in NAMED {
            assert_eq!(name.parse::<Key>(), Ok(*key));
            assert_eq!(key.to_string(), *name);
        }
        let ctrl_c = Key::ctrl('c').unwrap();
        assert_eq!("Ctrl-C".parse::<Key>(), Ok(ctrl_c));
        assert_eq!(Key::ctrl('C'), Some(ctrl_c));
        assert_eq!(ctrl_c.to_string(), "Ctrl-C");
        for bad in ['1', ' ', 'é', '-'] {
            assert_eq!(Key::ctrl(bad), None, "{bad}");
        }
        for bad in ["enter", "Ctrl-", "Ctrl-CC", "Ctrl-1", "F1", ""] {
            assert_eq!(bad.parse::<Key>(), Err(UnknownKey), "{bad}");
        }
        let keys: Vec<Key> = serde_json::from_str(r#"["Enter","Ctrl-D"]"#).unwrap();
        assert_eq!(keys, [Key::Enter, Key::ctrl('d').unwrap()]);
        assert_eq!(
            serde_json::to_string(&keys).unwrap(),
            r#"["Enter","Ctrl-D"]"#
        );
        assert!(serde_json::from_str::<Key>(r#""Nope""#).is_err());
    }
}
