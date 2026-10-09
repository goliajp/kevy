//! The append path's record encoder: a command's RESP multibulk frame is
//! written into its sink piece by piece (length headers from a stack
//! buffer, argument bytes straight from the caller's slices), and the v2
//! envelope's length and CRC32C are computed over the same pieces. The
//! bytes are exactly what [`crate::write_multibulk`] and
//! `record::write_record` produce; the frame is just never joined into
//! an intermediate buffer first.

use std::convert::Infallible;
use std::io::{self, Write};

use kevy_resp::ArgvView;

use crate::crc32c::crc32c_append;
use crate::record::RECORD_HEADER;

/// Longest run of framing bytes between two argument bodies:
/// `\r\n` + `*<argc>\r\n` + `$<len>\r\n`, each count up to 20 digits.
const RUN: usize = 2 + 2 * (1 + 20 + 2);

/// Feed `f` the frame of `args` in order; concatenated, the pieces are
/// the multibulk encoding.
fn for_each_piece<A, E, F>(args: &A, mut f: F) -> Result<(), E>
where
    A: ArgvView + ?Sized,
    F: FnMut(&[u8]) -> Result<(), E>,
{
    let mut run = [0u8; RUN];
    let mut n = put_count(&mut run, 0, b'*', args.len());
    for i in 0..args.len() {
        let a = &args[i];
        n = put_count(&mut run, n, b'$', a.len());
        f(&run[..n])?;
        f(a)?;
        run[..2].copy_from_slice(b"\r\n");
        n = 2;
    }
    f(&run[..n])
}

/// Every two-digit decimal, `00` to `99`, back to back.
const DIGIT_PAIRS: &[u8; 200] = b"00010203040506070809101112131415161718192021222324252627282930313233343536373839404142434445464748495051525354555657585960616263646566676869707172737475767778798081828384858687888990919293949596979899";

/// Write `<tag><decimal count>\r\n` at `run[at..]`, returning the new end.
/// A record's counts are nearly all one or two digits (the argument
/// count, a verb's length, a key's), so those take no division.
#[inline]
fn put_count(run: &mut [u8; RUN], at: usize, tag: u8, count: usize) -> usize {
    run[at] = tag;
    let mut end = at + 1;
    if count < 10 {
        run[end] = b'0' + count as u8;
        end += 1;
    } else if count < 100 {
        run[end..end + 2].copy_from_slice(&DIGIT_PAIRS[count * 2..count * 2 + 2]);
        end += 2;
    } else {
        end = put_long_count(run, end, count);
    }
    run[end..end + 2].copy_from_slice(b"\r\n");
    end + 2
}

/// `count`'s digits at `run[at..]`, two per division by 100.
fn put_long_count(run: &mut [u8; RUN], at: usize, count: usize) -> usize {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    let mut x = count;
    while x >= 100 {
        let pair = (x % 100) * 2;
        x /= 100;
        i -= 2;
        digits[i..i + 2].copy_from_slice(&DIGIT_PAIRS[pair..pair + 2]);
    }
    if x >= 10 {
        i -= 2;
        digits[i..i + 2].copy_from_slice(&DIGIT_PAIRS[x * 2..x * 2 + 2]);
    } else {
        i -= 1;
        digits[i] = b'0' + x as u8;
    }
    let d = &digits[i..];
    run[at..at + d.len()].copy_from_slice(d);
    at + d.len()
}

/// The v2 envelope header (`u32-LE len`, `u32-LE crc32c`) for the record
/// wrapping `args`'s multibulk frame.
pub(crate) fn record_header<A: ArgvView + ?Sized>(args: &A) -> [u8; RECORD_HEADER] {
    let (mut len, mut crc) = (0usize, 0u32);
    let Ok(()) = for_each_piece(args, |p| -> Result<(), Infallible> {
        len += p.len();
        crc = crc32c_append(crc, p);
        Ok(())
    });
    let mut h = [0u8; RECORD_HEADER];
    h[..4].copy_from_slice(&(len as u32).to_le_bytes());
    h[4..].copy_from_slice(&crc.to_le_bytes());
    h
}

/// Write one record: the envelope header when given (v2), then the frame.
pub(crate) fn write_frame<W, A>(
    w: &mut W,
    head: Option<&[u8; RECORD_HEADER]>,
    args: &A,
) -> io::Result<()>
where
    W: Write + ?Sized,
    A: ArgvView + ?Sized,
{
    if let Some(h) = head {
        w.write_all(h)?;
    }
    for_each_piece(args, |p| w.write_all(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_count_writes_what_format_writes() {
        let mut counts: Vec<usize> = (0..1000).collect();
        let mut p = 1usize;
        for _ in 0..19 {
            p = p.saturating_mul(10);
            counts.extend([p - 1, p, p + 1]);
        }
        counts.push(usize::MAX);
        for c in counts {
            let mut run = [0u8; RUN];
            let end = put_count(&mut run, 3, b'$', c);
            assert_eq!(&run[3..end], format!("${c}\r\n").as_bytes(), "{c}");
        }
    }
    use kevy_resp::Argv;

    fn argv(parts: &[&[u8]]) -> Argv {
        let mut a = Argv::default();
        for p in parts {
            a.push(p);
        }
        a
    }

    // the pieces join to the reference encodings, bare and enveloped
    #[test]
    fn pieces_match_reference_encoders() {
        let big = vec![0xA5u8; 300_000];
        let cases: Vec<Argv> = vec![
            argv(&[]),
            argv(&[b"PING"]),
            argv(&[b"SET", b"k", b""]),
            argv(&[b"SET", b"k", b"v"]),
            argv(&[b"SET", b"key", &big]),
            argv(&[b"HSET", b"h", b"f1", b"v1", b"f2", b"0123456789"]),
        ];
        for a in &cases {
            let mut want = Vec::new();
            crate::write_multibulk(&mut want, a).unwrap();
            let mut got = Vec::new();
            write_frame(&mut got, None, a).unwrap();
            assert_eq!(got, want, "bare frame of {} args", a.len());

            let mut want = Vec::new();
            crate::record::write_record_multibulk(&mut want, a, &mut Vec::new()).unwrap();
            let mut got = Vec::new();
            write_frame(&mut got, Some(&record_header(a)), a).unwrap();
            assert_eq!(got, want, "record of {} args", a.len());
        }
    }

    // pinned against bytes computed outside this crate, so a change shared
    // by the encoder and the reference cannot pass unnoticed
    #[test]
    fn set_record_matches_literal_bytes() {
        let mut got = Vec::new();
        let a = argv(&[b"SET", b"k", b"v"]);
        write_frame(&mut got, Some(&record_header(&a)), &a).unwrap();
        let mut want = vec![27, 0, 0, 0, 0x6b, 0x95, 0x66, 0x64];
        want.extend_from_slice(b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n");
        assert_eq!(got, want);
    }

    // a sink that fails exactly once, when `budget` bytes are spent, and
    // accepts everything after: a swallowed error shows up as bytes past
    // the failure point instead of hiding behind the next failed write
    struct Budget {
        out: Vec<u8>,
        budget: usize,
        failed: bool,
    }

    impl Write for Budget {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let room = if self.failed { usize::MAX } else { self.budget - self.out.len() };
            let n = buf.len().min(room);
            if n == 0 && !buf.is_empty() {
                self.failed = true;
                return Err(io::Error::other("sink full"));
            }
            self.out.extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // a write that fails anywhere in the record reports it, and what did
    // land is a prefix of the record, never other bytes
    #[test]
    fn a_failing_sink_surfaces_every_error() {
        let a = argv(&[b"SET", b"key", b"value"]);
        let head = record_header(&a);
        let mut full = Vec::new();
        write_frame(&mut full, Some(&head), &a).unwrap();
        for budget in 0..full.len() {
            let mut w = Budget { out: Vec::new(), budget, failed: false };
            assert!(write_frame(&mut w, Some(&head), &a).is_err(), "budget {budget}");
            assert_eq!(w.out, full[..budget], "budget {budget}");
        }
        let mut w = Budget { out: Vec::new(), budget: full.len(), failed: false };
        write_frame(&mut w, Some(&head), &a).unwrap();
        assert_eq!(w.out, full);
    }
}
