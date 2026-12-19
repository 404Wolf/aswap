//! One non-blocking framed connection: a decoder for what comes in, a
//! bounded queue for what goes out.
use super::CloseReason;
use crate::codec::{FrameDecoder, MAX_FRAME, encode};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

/// Default bound of one connection's output queue.
pub const MAX_QUEUED: usize = 8 << 20;

pub struct Conn {
    stream: UnixStream,
    dec: FrameDecoder,
    out: Vec<u8>,
    sent: usize,
    max_queued: usize,
    /// The peer closed its side (frames already buffered still count).
    pub eof: bool,
}
impl Conn {
    pub fn new(stream: UnixStream, max_queued: usize) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        super::sys::no_sigpipe(stream.as_raw_fd())?;
        Ok(Self {
            stream,
            dec: FrameDecoder::new(),
            out: Vec::new(),
            sent: 0,
            max_queued,
            eof: false,
        })
    }
    pub fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
    pub fn pollfd(&self) -> libc::pollfd {
        let mut events = libc::POLLIN;
        if self.wants_write() {
            events |= libc::POLLOUT;
        }
        libc::pollfd {
            fd: self.fd(),
            events,
            revents: 0,
        }
    }
    /// Reads what the socket has, up to one maximal frame's worth beyond
    /// what is buffered (the rest waits for the next round).
    pub fn read_available(&mut self) -> Result<(), CloseReason> {
        let mut chunk = [0u8; 64 * 1024];
        while !self.eof && self.dec.buffered() < MAX_FRAME + 4 {
            match self.stream.read(&mut chunk) {
                Ok(0) => self.eof = true,
                Ok(n) => self.dec.push(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(CloseReason::Io(e.kind())),
            }
        }
        Ok(())
    }
    /// The next buffered message; at end of stream, why it ended.
    pub fn next<T: DeserializeOwned>(&mut self) -> Option<Result<T, CloseReason>> {
        match self.dec.next_msg::<T>() {
            Some(r) => Some(r.map_err(CloseReason::from)),
            None if self.eof && self.dec.buffered() > 0 => Some(Err(CloseReason::Truncated)),
            None if self.eof => Some(Err(CloseReason::Closed)),
            None => None,
        }
    }
    /// Queues an encoded frame.
    pub fn queue_bytes(&mut self, frame: &[u8]) -> Result<(), CloseReason> {
        if self.out.len() - self.sent + frame.len() > self.max_queued {
            return Err(CloseReason::Overflow);
        }
        if self.sent == self.out.len() {
            self.out.clear();
            self.sent = 0;
        }
        self.out.extend_from_slice(frame);
        Ok(())
    }
    pub fn queue<T: Serialize>(&mut self, msg: &T) -> Result<(), CloseReason> {
        let frame = encode(msg).map_err(CloseReason::from)?;
        self.queue_bytes(&frame)
    }
    pub fn wants_write(&self) -> bool {
        self.sent < self.out.len()
    }
    /// Writes what the socket takes.
    pub fn flush(&mut self) -> Result<(), CloseReason> {
        while self.wants_write() {
            match super::sys::send(self.fd(), &self.out[self.sent..]) {
                Ok(0) => return Err(CloseReason::Closed),
                Ok(n) => self.sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    return Err(CloseReason::Closed);
                }
                Err(e) => return Err(CloseReason::Io(e.kind())),
            }
        }
        if self.sent == self.out.len() {
            self.out.clear();
            self.sent = 0;
        }
        Ok(())
    }
}
