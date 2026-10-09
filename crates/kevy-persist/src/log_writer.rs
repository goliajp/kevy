//! The log file's write buffer. Unlike `BufWriter`, a write never leaves
//! part of the byte stream behind: what the file does not take stays
//! buffered, in order, and goes out on a later flush. A record written in
//! several pieces therefore lands whole or not yet, never torn, and a disk
//! that refuses writes for a while (full, over its size limit) loses
//! nothing once it accepts them again.

use std::fs::File;
use std::io::{self, Write};

#[derive(Debug)]
pub(crate) struct LogWriter {
    file: File,
    buf: Vec<u8>,
    cap: usize,
    /// A write the file refused since the caller last asked; its bytes
    /// are in `buf`.
    error: Option<io::Error>,
}

impl LogWriter {
    pub(crate) fn with_capacity(cap: usize, file: File) -> Self {
        Self { file, buf: Vec::with_capacity(cap), cap, error: None }
    }

    pub(crate) fn get_ref(&self) -> &File {
        &self.file
    }

    pub(crate) fn get_mut(&mut self) -> &mut File {
        &mut self.file
    }

    /// The error a write met since the last call, if any. The bytes it
    /// could not write are still owed.
    pub(crate) fn take_error(&mut self) -> io::Result<()> {
        self.error.take().map_or(Ok(()), Err)
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        let (n, err) = write_prefix(&mut self.file, &self.buf);
        self.buf.drain(..n);
        err.map_or(Ok(()), Err)
    }
}

impl Write for LogWriter {
    /// Always takes all of `bytes`; a refusal is kept for
    /// [`LogWriter::take_error`] and the unwritten bytes stay buffered.
    #[inline]
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // a record is written in a handful of short pieces: one that fits
        // under the capacity is the whole answer
        if self.buf.len() + bytes.len() < self.cap {
            self.buf.extend_from_slice(bytes);
            return Ok(bytes.len());
        }
        self.write_past_cap(bytes)
    }

    #[inline]
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write(bytes).map(drop)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf()?;
        self.error = None;
        self.file.flush()
    }
}

impl LogWriter {
    /// A piece that reaches the capacity: flush first, or write a large
    /// piece straight to the file.
    #[cold]
    #[inline(never)]
    fn write_past_cap(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.buf.len() + bytes.len() > self.cap && self.error.is_none() {
            self.error = self.flush_buf().err();
        }
        let mut rest = bytes;
        if self.buf.is_empty() && rest.len() >= self.cap && self.error.is_none() {
            let (n, err) = write_prefix(&mut self.file, rest);
            rest = &rest[n..];
            self.error = err;
        }
        self.buf.extend_from_slice(rest);
        Ok(bytes.len())
    }
}

impl Drop for LogWriter {
    /// Hands the buffer to the file, as `BufWriter` does; what the file
    /// refuses now is lost with the writer.
    fn drop(&mut self) {
        let _unwritten = self.flush_buf();
    }
}

/// Write as much of `bytes` as the file takes: how many it took, and the
/// error that stopped it short.
pub(crate) fn write_prefix(file: &mut File, bytes: &[u8]) -> (usize, Option<io::Error>) {
    let mut done = 0;
    while done < bytes.len() {
        match file.write(&bytes[done..]) {
            Ok(0) => return (done, Some(io::ErrorKind::WriteZero.into())),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return (done, Some(e)),
        }
    }
    (done, None)
}
