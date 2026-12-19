//! Terminal output to [`Screen`]: a vt100 emulator per harness.
//!
//! A headless TUI (no real terminal behind the PTY) may ask the terminal
//! about itself and wait for the answer: the cursor position (`CSI 6 n`),
//! the status (`CSI 5 n`) and the device attributes (`CSI c`, `CSI > c`).
//! [`Term`] with `answer_queries` collects those answers for the harness to
//! write back; an interactive harness leaves that to the user's terminal.
use aswap_core::Screen;
use std::num::NonZeroU16;

/// A vt100 emulator of a fixed size.
pub struct Term {
    parser: vt100::Parser<Queries>,
}

#[derive(Default)]
struct Queries {
    answer: bool,
    replies: Vec<u8>,
}
impl vt100::Callbacks for Queries {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if !self.answer {
            return;
        }
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (c, i1, first) {
            ('n', None, 5) => self.replies.extend_from_slice(b"\x1b[0n"),
            ('n', marker @ (None | Some(b'?')), 6) => {
                let (row, col) = screen.cursor_position();
                let marker = if marker.is_some() { "?" } else { "" };
                let reply = format!("\x1b[{marker}{};{}R", row + 1, col + 1);
                self.replies.extend_from_slice(reply.as_bytes());
            }
            ('c', None, 0) => self.replies.extend_from_slice(b"\x1b[?1;2c"),
            ('c', Some(b'>'), 0) => self.replies.extend_from_slice(b"\x1b[>0;0;0c"),
            _ => {}
        }
    }
}

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

impl Term {
    /// An emulator of `cols` x `rows` without scrollback.
    pub fn new(cols: u16, rows: u16, answer_queries: bool) -> Self {
        let queries = Queries {
            answer: answer_queries,
            replies: Vec::new(),
        };
        Self {
            parser: vt100::Parser::new_with_callbacks(nonzero(rows), nonzero(cols), 0, queries),
        }
    }
    /// Feeds provider output.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }
    /// Feeds output written to a pipe, not a terminal: each `\n` is fed
    /// as `\r\n`, as a terminal's output processing (`ONLCR`) would.
    pub fn feed_cooked(&mut self, bytes: &[u8]) {
        for chunk in bytes.split_inclusive(|b| *b == b'\n') {
            match chunk.strip_suffix(b"\n") {
                Some(line) => {
                    self.parser.process(line);
                    self.parser.process(b"\r\n");
                }
                None => self.parser.process(chunk),
            }
        }
    }
    /// Answers owed to the provider's terminal queries, oldest first.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.parser.callbacks_mut().replies)
    }
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.parser.set_size(nonzero(rows), nonzero(cols));
    }
    /// (cols, rows).
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (cols.get(), rows.get())
    }
    /// Whether the provider asked for application cursor keys (`DECCKM`).
    pub fn application_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }
    /// The visible screen as text, with the cursor.
    pub fn screen(&self) -> Screen {
        let vt = self.parser.screen();
        let (cols, rows) = self.size();
        let (row, col) = vt.cursor_position();
        Screen::new(cols, rows, vt.rows(0, cols)).with_cursor(row, col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_becomes_a_screen() {
        let mut t = Term::new(20, 4, false);
        t.feed(b"\x1b[2J\x1b[Hhello\r\n\x1b[1mworld\x1b[0m  \r\n> ");
        let s = t.screen();
        assert_eq!((s.cols(), s.rows()), (20, 4));
        assert_eq!(s.line(0), Some("hello"));
        assert_eq!(s.line(1), Some("world"));
        assert_eq!(s.line(2), Some(">"));
        assert_eq!(s.cursor(), Some((2, 2)));
        // Redraw over the same rows.
        t.feed(b"\x1b[H\x1b[2Jbye");
        assert_eq!(t.screen().text(), "bye\n\n\n");
    }

    #[test]
    fn pipe_output_is_cooked() {
        let mut t = Term::new(20, 3, false);
        t.feed_cooked(b"one\ntwo\n");
        t.feed_cooked(b"thr");
        t.feed_cooked(b"ee");
        assert_eq!(t.screen().text(), "one\ntwo\nthree");
    }

    #[test]
    fn a_headless_term_answers_queries() {
        let mut t = Term::new(80, 24, true);
        t.feed(b"\x1b[3;5H\x1b[6n\x1b[5n\x1b[c\x1b[>c\x1b[?6n");
        assert_eq!(
            t.take_replies(),
            b"\x1b[3;5R\x1b[0n\x1b[?1;2c\x1b[>0;0;0c\x1b[?3;5R"
        );
        assert!(t.take_replies().is_empty());
        let mut quiet = Term::new(80, 24, false);
        quiet.feed(b"\x1b[6n");
        assert!(quiet.take_replies().is_empty());
    }

    #[test]
    fn resize_and_cursor_mode() {
        let mut t = Term::new(10, 2, false);
        assert!(!t.application_cursor());
        t.feed(b"\x1b[?1h");
        assert!(t.application_cursor());
        t.resize(30, 5);
        assert_eq!(t.size(), (30, 5));
        assert_eq!(t.screen().rows(), 5);
    }
}
