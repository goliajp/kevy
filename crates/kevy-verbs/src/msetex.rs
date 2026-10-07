//! `MSETEX numkeys key value [key value …] [NX | XX] [EX s | PX ms |
//! EXAT ts | PXAT ms-ts | KEEPTTL]`: several string keys written with one
//! deadline, all of them or — when `NX` / `XX` does not hold for every
//! key — none. Recorded as the `MSET`, or one `SET … PXAT` / `SET …
//! KEEPTTL` per key, that every reader of the log already takes; a
//! relative deadline is made absolute once, so every key gets the same.

use core::ops::Range;

use kevy_resp::{ArgvView, CmdError, encode_error, encode_integer};
use kevy_store::{SetCondition, Store};

use crate::Effect;
use crate::args::{arg_i64, upper_verb};
use crate::reply::{ERR_NOT_INT, ERR_SYNTAX, wrong_args};
use crate::set_options::{ExpireError, checked_expire_ms, now_ms};

/// What `MSETEX` does to the deadlines of the keys it writes.
///
/// ```
/// assert_ne!(kevy_verbs::msetex::MsetTtl::Clear, kevy_verbs::msetex::MsetTtl::Keep);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MsetTtl {
    /// None given: the keys lose their deadlines, as with `MSET`.
    Clear,
    /// `KEEPTTL`: each key keeps the deadline it has.
    Keep,
    /// One unix-ms deadline for every key; one already past removes them.
    At(u64),
}

/// When `MSETEX` writes.
///
/// ```
/// assert_ne!(kevy_verbs::msetex::MsetCond::Always, kevy_verbs::msetex::MsetCond::Nx);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MsetCond {
    /// Whatever the keys hold.
    Always,
    /// Only when none of the keys exists.
    Nx,
    /// Only when every key exists.
    Xx,
}

/// An `MSETEX` call, read and checked.
///
/// ```
/// let argv = kevy_resp::Argv::from(["MSETEX", "1", "k", "v", "NX", "PXAT", "9000"].map(|w| w.as_bytes().to_vec()).to_vec());
/// let m = kevy_verbs::msetex::parse_msetex(&argv).unwrap();
/// assert_eq!((m.pairs, m.cond, m.ttl), (2..4, kevy_verbs::msetex::MsetCond::Nx, kevy_verbs::msetex::MsetTtl::At(9000)));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MsetEx {
    /// Where the key-value pairs are in the arguments.
    pub pairs: Range<usize>,
    /// When the keys are written.
    pub cond: MsetCond,
    /// What becomes of their deadlines.
    pub ttl: MsetTtl,
}

/// The arguments of an `MSETEX`, or the refusal Redis answers. A relative
/// deadline is read against the clock here.
///
/// ```
/// let argv = kevy_resp::Argv::from(["MSETEX", "2", "k", "v"].map(|w| w.as_bytes().to_vec()).to_vec());
/// assert_eq!(kevy_verbs::msetex::parse_msetex(&argv).unwrap_err().as_wire(), "ERR wrong number of key-value pairs");
/// ```
///
/// # Errors
///
/// Returns the wrong-number-of-arguments error for fewer than four
/// arguments, `ERR invalid numkeys value` for a key count that is not in
/// `1..=i32::MAX`, `ERR wrong number of key-value pairs` when the pairs run
/// past the end, a syntax error for an unknown or repeated option or one
/// missing its value, and the not-an-integer or invalid-expire-time error
/// for a bad deadline.
pub fn parse_msetex<A: ArgvView + ?Sized>(args: &A) -> Result<MsetEx, CmdError> {
    if args.len() < 4 {
        return Err(CmdError::from("ERR wrong number of arguments for 'msetex' command"));
    }
    let n = arg_i64(&args[1])
        .filter(|&n| (1..=i64::from(i32::MAX)).contains(&n))
        .ok_or(CmdError::from("ERR invalid numkeys value"))?;
    let end = 2 + 2 * n as usize;
    if end > args.len() {
        return Err(CmdError::from("ERR wrong number of key-value pairs"));
    }
    let (cond, ttl) = options(args, end)?;
    let ttl = match ttl {
        Ttl::None => MsetTtl::Clear,
        Ttl::Keep => MsetTtl::Keep,
        Ttl::Timed((secs, relative), raw) => {
            let ms = checked_expire_ms(raw, secs, relative).map_err(|e| match e {
                ExpireError::NotInteger => CmdError::from(ERR_NOT_INT),
                ExpireError::Invalid => {
                    CmdError::from("ERR invalid expire time in 'msetex' command")
                }
            })?;
            MsetTtl::At(if relative { now_ms() + ms } else { ms })
        }
    };
    Ok(MsetEx { pairs: 2..end, cond, ttl })
}

/// A deadline option as written: `(seconds, relative)` and its value.
enum Ttl<'a> {
    None,
    Keep,
    Timed((bool, bool), &'a [u8]),
}

/// The options after the pairs, their grammar alone: a value is read only
/// once every word is known good. Repeating an option is allowed, the
/// last value counting; two different ones of a group are not.
fn options<A: ArgvView + ?Sized>(args: &A, from: usize) -> Result<(MsetCond, Ttl<'_>), CmdError> {
    let (mut cond, mut ttl) = (MsetCond::Always, Ttl::None);
    let mut i = from;
    while i < args.len() {
        let mut buf = [0u8; 32];
        let word = upper_verb(&args[i], &mut buf);
        let kind = match word {
            b"EX" => Some((true, true)),
            b"PX" => Some((false, true)),
            b"EXAT" => Some((true, false)),
            b"PXAT" => Some((false, false)),
            _ => None,
        };
        match (word, kind, &ttl) {
            (b"NX" | b"XX", ..) => {
                let c = if word == b"NX" { MsetCond::Nx } else { MsetCond::Xx };
                if cond != MsetCond::Always && cond != c {
                    return Err(CmdError::from(ERR_SYNTAX));
                }
                cond = c;
            }
            (b"KEEPTTL", _, Ttl::None | Ttl::Keep) => ttl = Ttl::Keep,
            (_, Some(k), Ttl::None) => {
                ttl = Ttl::Timed(k, args.get(i + 1).ok_or(CmdError::from(ERR_SYNTAX))?)
            }
            (_, Some(k), Ttl::Timed(was, _)) if *was == k => {
                ttl = Ttl::Timed(k, args.get(i + 1).ok_or(CmdError::from(ERR_SYNTAX))?);
            }
            _ => return Err(ERR_SYNTAX.into()),
        }
        i += if kind.is_some() { 2 } else { 1 };
    }
    Ok((cond, ttl))
}

/// Write `pairs` as `ttl` says, and the frames that record it: one `MSET`
/// for keys that lose their deadlines, else one `SET` per key. The caller
/// has judged the condition.
///
/// ```
/// use kevy_verbs::msetex::{MsetTtl, write_msetex};
/// let mut store = kevy_store::Store::new();
/// let frames = write_msetex(&mut store, &[(b"k", b"v")], MsetTtl::At(99_999_999_999_999));
/// assert_eq!(frames, [["SET", "k", "v", "PXAT", "99999999999999"].map(|w| w.as_bytes().to_vec()).to_vec()]);
/// ```
pub fn write_msetex(
    store: &mut Store,
    pairs: &[(&[u8], &[u8])],
    ttl: MsetTtl,
) -> Vec<Vec<Vec<u8>>> {
    let set = |k: &[u8], v: &[u8], tail: &[&[u8]]| {
        let mut f = vec![b"SET".to_vec(), k.to_vec(), v.to_vec()];
        f.extend(tail.iter().map(|t| t.to_vec()));
        f
    };
    match ttl {
        MsetTtl::Clear => {
            let mut f = vec![b"MSET".to_vec()];
            for (k, v) in pairs {
                store.set_slice(k, v, None, SetCondition::Always);
                f.extend([k.to_vec(), v.to_vec()]);
            }
            vec![f]
        }
        MsetTtl::Keep => pairs
            .iter()
            .map(|(k, v)| {
                store.set_slice_keep_ttl(k, v);
                set(k, v, &[b"KEEPTTL"])
            })
            .collect(),
        MsetTtl::At(at) => {
            let at_text = at.to_string();
            pairs
                .iter()
                .map(|(k, v)| {
                    store.set_slice(k, v, None, SetCondition::Always);
                    store.expire_at_unix_ms(k, at);
                    set(k, v, &[b"PXAT", at_text.as_bytes()])
                })
                .collect()
        }
    }
}

/// Whether `cond` lets the write happen, keys on one store.
pub fn msetex_allowed(store: &mut Store, keys: &[&[u8]], cond: MsetCond) -> bool {
    match cond {
        MsetCond::Always => true,
        MsetCond::Nx => store.exists(keys) == 0,
        MsetCond::Xx => store.exists(keys) == keys.len(),
    }
}

pub(crate) fn msetex<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Effect {
    if args.len() < 4 {
        wrong_args(out, "msetex");
        return Effect::Unchanged;
    }
    let m = match parse_msetex(args) {
        Ok(m) => m,
        Err(e) => {
            encode_error(out, e.as_wire());
            return Effect::Unchanged;
        }
    };
    let pairs: Vec<(&[u8], &[u8])> = m.pairs.step_by(2).map(|i| (&args[i], &args[i + 1])).collect();
    let keys: Vec<&[u8]> = pairs.iter().map(|p| p.0).collect();
    if !msetex_allowed(store, &keys, m.cond) {
        encode_integer(out, 0);
        return Effect::Unchanged;
    }
    let mut frames = write_msetex(store, &pairs, m.ttl);
    encode_integer(out, 1);
    match frames.len() {
        1 => Effect::Record(frames.remove(0)),
        _ => Effect::Records(frames),
    }
}
