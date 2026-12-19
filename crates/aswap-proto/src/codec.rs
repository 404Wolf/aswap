//! The frame codec: a `u32` big-endian length, at most [`MAX_FRAME`], then
//! exactly one JSON value of that many bytes.
//!
//! [`FrameDecoder`] decodes incrementally (for non-blocking sockets in a
//! poll loop); [`read_frame`] and [`write_frame`] work on blocking streams.
//! An oversize length is refused before any of its body is read or
//! allocated; after any decode error the stream is out of step and must be
//! closed.
use serde::{Serialize, de::DeserializeOwned};
use std::fmt;
use std::io::{self, Read, Write};

/// The largest frame body: 1 MiB.
pub const MAX_FRAME: usize = 1 << 20;
const HEADER: usize = 4;

/// Why a frame could not be sent or received. Fixed codes: never a peer's
/// bytes or a serde message (which can quote them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// A length over [`MAX_FRAME`].
    Oversize,
    /// A zero length, a body that is not one JSON value, or a value of the
    /// wrong shape.
    Malformed,
    /// The peer closed the stream (cleanly, between frames).
    Closed,
    /// The peer closed the stream inside a frame.
    Truncated,
    Io(io::ErrorKind),
}
impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Oversize => f.write_str("frame over 1 MiB"),
            Self::Malformed => f.write_str("malformed frame"),
            Self::Closed => f.write_str("connection closed"),
            Self::Truncated => f.write_str("connection closed inside a frame"),
            Self::Io(kind) => write!(f, "i/o error: {kind}"),
        }
    }
}
impl std::error::Error for FrameError {}
impl From<io::Error> for FrameError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind())
    }
}

/// Encodes `msg` as one frame (header and body).
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, FrameError> {
    let mut out = vec![0; HEADER];
    serde_json::to_writer(&mut out, msg).map_err(|_| FrameError::Malformed)?;
    let len = out.len() - HEADER;
    if len > MAX_FRAME {
        return Err(FrameError::Oversize);
    }
    out[..HEADER].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(out)
}

/// Decodes one frame body.
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, FrameError> {
    serde_json::from_slice(body).map_err(|_| FrameError::Malformed)
}

fn body_len(header: [u8; HEADER]) -> Result<usize, FrameError> {
    let len = u32::from_be_bytes(header) as usize;
    match len {
        0 => Err(FrameError::Malformed),
        n if n > MAX_FRAME => Err(FrameError::Oversize),
        n => Ok(n),
    }
}

/// Writes `msg` as one frame and flushes.
pub fn write_frame<T: Serialize>(w: &mut impl Write, msg: &T) -> Result<(), FrameError> {
    w.write_all(&encode(msg)?)?;
    w.flush()?;
    Ok(())
}

/// Reads one frame. [`FrameError::Closed`] at a clean end of stream.
pub fn read_frame<T: DeserializeOwned>(r: &mut impl Read) -> Result<T, FrameError> {
    let mut header = [0; HEADER];
    let mut got = 0;
    while got < HEADER {
        match r.read(&mut header[got..]) {
            Ok(0) if got == 0 => return Err(FrameError::Closed),
            Ok(0) => return Err(FrameError::Truncated),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    let mut body = vec![0; body_len(header)?];
    r.read_exact(&mut body).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => FrameError::Truncated,
        kind => FrameError::Io(kind),
    })?;
    decode(&body)
}

/// Splits a byte stream into frame bodies.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// Bytes of `buf` already handed out.
    start: usize,
}
impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }
    /// Appends bytes read from the stream.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        self.buf.extend_from_slice(bytes);
    }
    /// Bytes buffered and not yet handed out.
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.start
    }
    /// How many more bytes the next frame needs (0: a frame, or an error,
    /// is ready for [`next_frame`](Self::next_frame)). Never more than one
    /// header plus [`MAX_FRAME`].
    pub fn wants(&self) -> usize {
        let rest = &self.buf[self.start..];
        if rest.len() < HEADER {
            return HEADER - rest.len();
        }
        let header = [rest[0], rest[1], rest[2], rest[3]];
        match body_len(header) {
            Ok(n) => (HEADER + n).saturating_sub(rest.len()),
            Err(_) => 0,
        }
    }
    /// The next complete frame body, if one is buffered. An error leaves
    /// the decoder unusable (the stream is out of step).
    pub fn next_frame(&mut self) -> Option<Result<Vec<u8>, FrameError>> {
        let rest = &self.buf[self.start..];
        if rest.len() < HEADER {
            return None;
        }
        let len = match body_len([rest[0], rest[1], rest[2], rest[3]]) {
            Ok(n) => n,
            Err(e) => return Some(Err(e)),
        };
        if rest.len() < HEADER + len {
            return None;
        }
        let body = rest[HEADER..HEADER + len].to_vec();
        self.start += HEADER + len;
        if self.start > MAX_FRAME {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        Some(Ok(body))
    }
    /// The next frame, decoded as `T`.
    pub fn next_msg<T: DeserializeOwned>(&mut self) -> Option<Result<T, FrameError>> {
        self.next_frame().map(|body| body.and_then(|b| decode(&b)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Msg {
        n: u32,
        text: String,
    }

    fn msg(n: u32) -> Msg {
        Msg {
            n,
            text: "x".repeat(n as usize),
        }
    }

    #[test]
    fn frames_round_trip_through_streams_and_the_decoder() {
        let mut wire = Vec::new();
        for n in [1, 50, 3] {
            write_frame(&mut wire, &msg(n)).unwrap();
        }
        let mut r = wire.as_slice();
        for n in [1, 50, 3] {
            assert_eq!(read_frame::<Msg>(&mut r).unwrap(), msg(n));
        }
        assert_eq!(read_frame::<Msg>(&mut r), Err(FrameError::Closed));

        // Byte by byte through the decoder.
        let mut dec = FrameDecoder::new();
        let mut got = Vec::new();
        for b in &wire {
            assert!(dec.wants() > 0);
            dec.push(std::slice::from_ref(b));
            while let Some(m) = dec.next_msg::<Msg>() {
                got.push(m.unwrap().n);
            }
        }
        assert_eq!(got, [1, 50, 3]);
        assert_eq!(dec.buffered(), 0);
    }

    #[test]
    fn the_header_is_a_big_endian_length_and_the_body_one_json_value() {
        let frame = encode(&msg(2)).unwrap();
        let body = br#"{"n":2,"text":"xx"}"#;
        assert_eq!(&frame[..4], &(body.len() as u32).to_be_bytes());
        assert_eq!(&frame[4..], body);
        // Two values in one frame are refused.
        let mut two = (body.len() as u32 * 2).to_be_bytes().to_vec();
        two.extend_from_slice(body);
        two.extend_from_slice(body);
        assert_eq!(
            read_frame::<Msg>(&mut two.as_slice()),
            Err(FrameError::Malformed)
        );
    }

    #[test]
    fn oversize_frames_are_refused_before_their_body() {
        // A header announcing MAX + 1 with no body: refused at once, nothing
        // allocated or awaited.
        let header = ((MAX_FRAME + 1) as u32).to_be_bytes();
        assert_eq!(
            read_frame::<Msg>(&mut header.as_slice()),
            Err(FrameError::Oversize)
        );
        let mut dec = FrameDecoder::new();
        dec.push(&header);
        assert_eq!(dec.wants(), 0);
        assert_eq!(dec.next_msg::<Msg>(), Some(Err(FrameError::Oversize)));
        // u32::MAX too.
        let mut dec = FrameDecoder::new();
        dec.push(&u32::MAX.to_be_bytes());
        assert_eq!(dec.next_frame(), Some(Err(FrameError::Oversize)));

        // Exactly MAX is allowed; one byte more is refused on encode.
        let fits = "y".repeat(MAX_FRAME - 2);
        let frame = encode(&fits).unwrap();
        assert_eq!(frame.len(), 4 + MAX_FRAME);
        assert_eq!(read_frame::<String>(&mut frame.as_slice()).unwrap(), fits);
        let over = "y".repeat(MAX_FRAME - 1);
        assert_eq!(encode(&over), Err(FrameError::Oversize));
    }

    #[test]
    fn empty_garbage_and_truncated_frames_are_errors() {
        let zero = 0u32.to_be_bytes();
        assert_eq!(
            read_frame::<Msg>(&mut zero.as_slice()),
            Err(FrameError::Malformed)
        );
        let mut garbage = 3u32.to_be_bytes().to_vec();
        garbage.extend_from_slice(b"{{{");
        assert_eq!(
            read_frame::<Msg>(&mut garbage.as_slice()),
            Err(FrameError::Malformed)
        );
        let frame = encode(&msg(4)).unwrap();
        assert_eq!(
            read_frame::<Msg>(&mut &frame[..frame.len() - 1]),
            Err(FrameError::Truncated)
        );
        assert_eq!(
            read_frame::<Msg>(&mut &frame[..2]),
            Err(FrameError::Truncated)
        );
        // The error never quotes the peer's bytes.
        assert_eq!(FrameError::Malformed.to_string(), "malformed frame");
    }
}
