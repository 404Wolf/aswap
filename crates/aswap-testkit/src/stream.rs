//! The fake-tui's numbered output stream.
//!
//! While a streaming state is active the fake writes `<prefix><seq:08>\r\n`
//! every `interval_ms`, with `seq` counting from 1 over the process
//! lifetime. A test that relays the output (for example across a hot
//! handoff) checks with [`check`] that every number arrived exactly once
//! and in order.

/// Default line prefix.
pub const DEFAULT_PREFIX: &str = "#seq:";

/// Digits in a sequence number.
pub const DIGITS: usize = 8;

/// The numbered line for `seq`.
pub fn line(prefix: &str, seq: u64) -> String {
    format!("{prefix}{seq:0width$}\r\n", width = DIGITS)
}

/// A contiguous run of sequence numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub first: u64,
    pub last: u64,
}

impl Span {
    /// Number of lines in the span.
    pub fn len(&self) -> u64 {
        self.last - self.first + 1
    }

    /// Never true: a span has at least one line.
    pub fn is_empty(&self) -> bool {
        false
    }
}

/// What went wrong with a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    /// No numbered line found.
    Empty,
    /// `next` followed `prev` with numbers missing in between.
    Gap { prev: u64, next: u64 },
    /// `seq` appeared again (or went backwards) after `prev`.
    Duplicate { prev: u64, seq: u64 },
    /// The stream did not start at 1 (only from [`check_from_start`]).
    LateStart { first: u64 },
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamError::Empty => write!(f, "no numbered lines"),
            StreamError::Gap { prev, next } => write!(f, "lost lines between {prev} and {next}"),
            StreamError::Duplicate { prev, seq } => {
                write!(f, "line {seq} repeated or reordered after {prev}")
            }
            StreamError::LateStart { first } => write!(f, "stream starts at {first}, not 1"),
        }
    }
}

impl std::error::Error for StreamError {}

/// Every sequence number found in `output`, in order. Other bytes (screen
/// drawing, escapes) between lines are ignored.
pub fn numbers(output: &[u8], prefix: &str) -> Vec<u64> {
    let prefix = prefix.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while let Some(offset) = find(&output[index..], prefix) {
        let start = index + offset + prefix.len();
        let digits = output.get(start..start + DIGITS);
        if let Some(digits) = digits.filter(|d| d.iter().all(u8::is_ascii_digit)) {
            let text = std::str::from_utf8(digits).expect("ascii digits");
            found.push(text.parse().expect("eight digits fit in u64"));
            index = start + DIGITS;
        } else {
            index = start;
        }
    }
    found
}

/// Check that the numbered lines in `output` form one contiguous run.
pub fn check(output: &[u8], prefix: &str) -> Result<Span, StreamError> {
    let numbers = numbers(output, prefix);
    let (&first, rest) = numbers.split_first().ok_or(StreamError::Empty)?;
    let mut prev = first;
    for &seq in rest {
        if seq <= prev {
            return Err(StreamError::Duplicate { prev, seq });
        }
        if seq != prev + 1 {
            return Err(StreamError::Gap { prev, next: seq });
        }
        prev = seq;
    }
    Ok(Span { first, last: prev })
}

/// Like [`check`], and the run must start at 1.
pub fn check_from_start(output: &[u8], prefix: &str) -> Result<Span, StreamError> {
    let span = check(output, prefix)?;
    if span.first != 1 {
        return Err(StreamError::LateStart { first: span.first });
    }
    Ok(span)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(seqs: &[u64]) -> Vec<u8> {
        let mut out = b"\x1b[H\x1b[2Jscreen\r\n".to_vec();
        for &seq in seqs {
            out.extend_from_slice(line(DEFAULT_PREFIX, seq).as_bytes());
        }
        out
    }

    #[test]
    fn contiguous() {
        let span = check_from_start(&stream(&[1, 2, 3]), DEFAULT_PREFIX).unwrap();
        assert_eq!(span, Span { first: 1, last: 3 });
        assert_eq!(span.len(), 3);
    }

    #[test]
    fn detects_loss_duplication_and_late_start() {
        let p = DEFAULT_PREFIX;
        assert_eq!(
            check(&stream(&[1, 2, 4]), p),
            Err(StreamError::Gap { prev: 2, next: 4 })
        );
        assert_eq!(
            check(&stream(&[1, 2, 2]), p),
            Err(StreamError::Duplicate { prev: 2, seq: 2 })
        );
        assert_eq!(check(&stream(&[]), p), Err(StreamError::Empty));
        assert_eq!(
            check_from_start(&stream(&[5, 6]), p),
            Err(StreamError::LateStart { first: 5 })
        );
    }

    #[test]
    fn ignores_truncated_tail() {
        let mut out = stream(&[1, 2]);
        out.extend_from_slice(b"#seq:0000");
        assert_eq!(numbers(&out, DEFAULT_PREFIX), vec![1, 2]);
    }
}
