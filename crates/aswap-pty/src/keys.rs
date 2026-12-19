//! [`Key`] to the bytes a terminal sends for it.
use aswap_core::Key;

/// The bytes for `key`. `application_cursor` is the terminal's `DECCKM`
/// mode (see [`crate::term::Term::application_cursor`]): arrows, Home and
/// End are sent as `ESC O x` instead of `ESC [ x` then.
pub fn encode(key: Key, application_cursor: bool) -> Vec<u8> {
    let cursor = |c: u8| {
        if application_cursor {
            vec![0x1b, b'O', c]
        } else {
            vec![0x1b, b'[', c]
        }
    };
    match key {
        Key::Enter => b"\r".to_vec(),
        Key::Escape => b"\x1b".to_vec(),
        Key::Tab => b"\t".to_vec(),
        Key::BackTab => b"\x1b[Z".to_vec(),
        Key::Backspace => b"\x7f".to_vec(),
        Key::Space => b" ".to_vec(),
        Key::Up => cursor(b'A'),
        Key::Down => cursor(b'B'),
        Key::Right => cursor(b'C'),
        Key::Left => cursor(b'D'),
        Key::Home => cursor(b'H'),
        Key::End => cursor(b'F'),
        Key::PageUp => b"\x1b[5~".to_vec(),
        Key::PageDown => b"\x1b[6~".to_vec(),
        Key::Ctrl(letter) => vec![(letter.get() as u8) & 0x1f],
    }
}

/// The bytes for `keys`, in order.
pub fn encode_all(keys: &[Key], application_cursor: bool) -> Vec<u8> {
    keys.iter()
        .flat_map(|k| encode(*k, application_cursor))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_encode_like_a_terminal() {
        let k = |name: &str| name.parse::<Key>().unwrap();
        assert_eq!(encode(k("Enter"), false), b"\r");
        assert_eq!(encode(k("Escape"), false), b"\x1b");
        assert_eq!(encode(k("Up"), false), b"\x1b[A");
        assert_eq!(encode(k("Up"), true), b"\x1bOA");
        assert_eq!(encode(k("End"), true), b"\x1bOF");
        assert_eq!(encode(k("PageDown"), true), b"\x1b[6~");
        assert_eq!(encode(k("BackTab"), false), b"\x1b[Z");
        assert_eq!(encode(k("Ctrl-C"), false), [3]);
        assert_eq!(encode(k("Ctrl-D"), false), [4]);
        assert_eq!(
            encode_all(&[k("Down"), k("Enter")], false),
            b"\x1b[B\r".to_vec()
        );
    }
}
