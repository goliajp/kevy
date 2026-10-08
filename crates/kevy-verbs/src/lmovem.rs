//! `LMOVEM source destination LEFT|RIGHT LEFT|RIGHT [COUNT n | EXACTLY n
//! OBO | BULK]` (Redis 8.10): several elements moved between two lists.
//! Recorded as the `LPOP` / `RPOP` that took them and the `LPUSH` /
//! `RPUSH` that put them down — with a `PEXPIREAT` after, when one list
//! moved whole onto itself kept its deadline, which the replayed take
//! would drop.
//!
//! ```
//! use kevy_verbs::exec;
//! let argv = |s: &str| kevy_resp::Argv::from(s.split(' ').map(|p| p.as_bytes().to_vec()).collect::<Vec<_>>());
//! let mut store = kevy_store::Store::new();
//! store.rpush(b"s", &[b"a", b"b", b"c"]).unwrap();
//! let mut out = Vec::new();
//! exec(&mut store, b"LMOVEM", &argv("LMOVEM s d LEFT RIGHT COUNT 2 BULK"), &mut out);
//! assert_eq!(store.lrange(b"d", 0, -1).unwrap(), [b"a".to_vec(), b"b".to_vec()]);
//! assert_eq!(store.lrange(b"s", 0, -1).unwrap(), [b"c".to_vec()]);
//! ```

use kevy_resp::{ArgvView, CmdError, encode_array_len, encode_bulk, encode_error};
use kevy_store::{ListEnd, ListMoveMany, Store};

use crate::Effect;
use crate::args::arg_i64;
use crate::reply::{ERR_SYNTAX, store_err, wrong_args};

/// The ends and the count of an `LMOVEM` / `BLMOVEM`, read from `args`
/// with its options from argument `opts` on (5 for `LMOVEM`, 6 for
/// `BLMOVEM`, whose timeout comes first).
///
/// ```
/// let argv = kevy_resp::Argv::from(["LMOVEM", "s", "d", "LEFT", "RIGHT", "EXACTLY", "2", "BULK"].map(|w| w.as_bytes().to_vec()).to_vec());
/// let (from, to, how) = kevy_verbs::lmovem::parse_lmovem(&argv, 5).unwrap();
/// assert_eq!((from, to, how.count, how.exact, how.bulk), (kevy_store::ListEnd::Left, kevy_store::ListEnd::Right, 2, true, true));
/// ```
///
/// # Errors
///
/// Returns the wrong-number-of-arguments error when there are fewer than
/// `opts` arguments, a syntax error when an end is not `LEFT` or `RIGHT`
/// or the options are not `COUNT|EXACTLY <n> BULK|OBO`, and `ERR count
/// should be greater than 0` for a count that is not a positive integer.
pub fn parse_lmovem<A: ArgvView + ?Sized>(
    args: &A,
    opts: usize,
) -> Result<(ListEnd, ListEnd, ListMoveMany), CmdError> {
    let end = |a: &[u8]| {
        if a.eq_ignore_ascii_case(b"LEFT") {
            Some(ListEnd::Left)
        } else if a.eq_ignore_ascii_case(b"RIGHT") {
            Some(ListEnd::Right)
        } else {
            None
        }
    };
    if args.len() < opts {
        return Err(CmdError::from(if opts == 5 {
            "ERR wrong number of arguments for 'lmovem' command"
        } else {
            "ERR wrong number of arguments for 'blmovem' command"
        }));
    }
    let (Some(from), Some(to)) = (end(&args[3]), end(&args[4])) else {
        return Err(ERR_SYNTAX.into());
    };
    let single = ListMoveMany::at_most(1);
    let how = match args.len().saturating_sub(opts) {
        0 => single,
        3 => {
            let exact = args[opts].eq_ignore_ascii_case(b"EXACTLY");
            if !exact && !args[opts].eq_ignore_ascii_case(b"COUNT") {
                return Err(ERR_SYNTAX.into());
            }
            let count = arg_i64(&args[opts + 1])
                .filter(|&n| n > 0)
                .ok_or(CmdError::from("ERR count should be greater than 0"))?;
            let order = &args[opts + 2];
            let bulk = order.eq_ignore_ascii_case(b"BULK");
            if !bulk && !order.eq_ignore_ascii_case(b"OBO") {
                return Err(ERR_SYNTAX.into());
            }
            let count = usize::try_from(count).unwrap_or(usize::MAX);
            let how =
                if exact { ListMoveMany::exactly(count) } else { ListMoveMany::at_most(count) };
            if bulk { how.in_bulk() } else { how }
        }
        _ => return Err(ERR_SYNTAX.into()),
    };
    Ok((from, to, how))
}

pub(crate) fn lmovem<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Effect {
    if args.len() < 5 {
        wrong_args(out, "lmovem");
        return Effect::Unchanged;
    }
    let (from, to, how) = match parse_lmovem(args, 5) {
        Ok(p) => p,
        Err(e) => {
            encode_error(out, e.as_wire());
            return Effect::Unchanged;
        }
    };
    run(store, args, out, from, to, how)
}

/// The move itself, its reply and its record.
fn run<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
    from: ListEnd,
    to: ListEnd,
    how: ListMoveMany,
) -> Effect {
    let (src, dst) = (&args[1], &args[2]);
    // one list moved whole onto itself keeps its deadline, which the record
    // has to carry: how long it was is read before the move
    let before = if src == dst { store.llen(src).ok() } else { None };
    match store.lmovem(src, dst, from, to, how) {
        Ok(Some(moved)) => {
            encode_array_len(out, moved.len() as i64);
            moved.iter().for_each(|m| encode_bulk(out, m));
            let whole = before == Some(moved.len());
            record(store, (src, dst), (from, to), moved, whole)
        }
        Ok(None) => {
            encode_array_len(out, -1);
            Effect::Unchanged
        }
        Err(e) => {
            store_err(out, e);
            Effect::Unchanged
        }
    }
}

/// `BLMOVEM source destination LEFT|RIGHT LEFT|RIGHT timeout [COUNT n |
/// EXACTLY n  OBO | BULK]`: `LMOVEM`, except that a source with nothing
/// to move — empty, or holding fewer than `EXACTLY` asks — writes nothing,
/// so a caller that can block parks.
pub(crate) fn blmovem<A: ArgvView + ?Sized>(
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Effect {
    if args.len() < 6 {
        wrong_args(out, "blmovem");
        return Effect::Unchanged;
    }
    // the ends, then the timeout, then the count, as Redis reads them
    let refusal = if sides_known(args) {
        crate::list_move::timeout_refusal(&args[5])
            .map_or_else(|| parse_lmovem(args, 6), |e| Err(CmdError::from(e)))
    } else {
        Err(CmdError::from(ERR_SYNTAX))
    };
    let (from, to, how) = match refusal {
        Ok(p) => p,
        Err(e) => {
            encode_error(out, e.as_wire());
            return Effect::Unchanged;
        }
    };
    match store.llen(&args[1]) {
        Ok(n) if n == 0 || (how.exact && n < how.count) => return Effect::Unchanged,
        Ok(_) => {}
        Err(e) => {
            store_err(out, e);
            return Effect::Unchanged;
        }
    }
    run(store, args, out, from, to, how)
}

fn sides_known<A: ArgvView + ?Sized>(args: &A) -> bool {
    let side = |a: &[u8]| a.eq_ignore_ascii_case(b"LEFT") || a.eq_ignore_ascii_case(b"RIGHT");
    side(&args[3]) && side(&args[4])
}

/// The take, the pushes, and — when one list moved `whole` onto itself —
/// the deadline it kept. `moved` is as the destination now holds it.
fn record(
    store: &Store,
    (src, dst): (&[u8], &[u8]),
    (from, to): (ListEnd, ListEnd),
    mut moved: Vec<Vec<u8>>,
    whole: bool,
) -> Effect {
    let n = moved.len();
    let pop: &[u8] = if from == ListEnd::Left { b"LPOP" } else { b"RPOP" };
    let mut frames = vec![vec![pop.to_vec(), src.to_vec(), n.to_string().into_bytes()]];
    // pushed one by one onto the left end, the last lands first
    if to == ListEnd::Left {
        moved.reverse();
    }
    let push: &[u8] = if to == ListEnd::Left { b"LPUSH" } else { b"RPUSH" };
    let mut put = vec![push.to_vec(), dst.to_vec()];
    put.extend(moved);
    frames.push(put);
    if whole && let Some(at) = store.deadline_unix_ms(src) {
        frames.push(vec![b"PEXPIREAT".to_vec(), src.to_vec(), at.to_string().into_bytes()]);
    }
    Effect::Records(frames)
}
