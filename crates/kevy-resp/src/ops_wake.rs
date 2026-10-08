//! Which key a waking write gave data to: what [`crate::ops_table::OpSpec::wake_idx`]
//! names.

use crate::ArgvView;

/// The `wake_idx` of a verb whose fed key follows a `STORE` / `STOREDIST`
/// option (`SORT`, `GEORADIUS`, `GEORADIUSBYMEMBER`) rather than sitting
/// at a fixed index.
///
/// ```
/// use kevy_resp::ops_table::WAKE_AT_STORE;
/// assert_eq!(WAKE_AT_STORE, u8::MAX);
/// ```
pub const WAKE_AT_STORE: u8 = u8::MAX;

/// The key `args` gave data to, by its verb's `wake_idx`.
///
/// ```
/// use kevy_resp::Argv;
/// use kevy_resp::ops_table::{WAKE_AT_STORE, wake_key};
/// let lmove = Argv::from(vec![b"LMOVE".to_vec(), b"a".to_vec(), b"b".to_vec(), b"LEFT".to_vec(), b"RIGHT".to_vec()]);
/// assert_eq!(wake_key(&lmove, 2), Some(&b"b"[..]));
/// let sort = Argv::from(vec![b"SORT".to_vec(), b"src".to_vec(), b"store".to_vec(), b"dst".to_vec()]);
/// assert_eq!(wake_key(&sort, WAKE_AT_STORE), Some(&b"dst"[..]));
/// let unsorted = Argv::from(vec![b"SORT".to_vec(), b"src".to_vec()]);
/// assert_eq!(wake_key(&unsorted, WAKE_AT_STORE), None);
/// ```
pub fn wake_key<A: ArgvView + ?Sized>(args: &A, wake_idx: u8) -> Option<&[u8]> {
    wake_key_index(args.len(), |i| &args[i], wake_idx).map(|i| &args[i])
}

/// [`wake_key`]'s index, for arguments held as `n` slices that `arg`
/// reads by position.
///
/// ```
/// use kevy_resp::ops_table::{WAKE_AT_STORE, wake_key_index};
/// let argv: [&[u8]; 4] = [b"SORT", b"src", b"STORE", b"dst"];
/// assert_eq!(wake_key_index(argv.len(), |i| argv[i], WAKE_AT_STORE), Some(3));
/// assert_eq!(wake_key_index(argv.len(), |i| argv[i], 7), None);
/// ```
pub fn wake_key_index<'a>(
    n: usize,
    arg: impl Fn(usize) -> &'a [u8],
    wake_idx: u8,
) -> Option<usize> {
    if wake_idx != WAKE_AT_STORE {
        return Some(usize::from(wake_idx)).filter(|&i| i < n);
    }
    let at = (2..n).find(|&i| {
        let a = arg(i);
        a.eq_ignore_ascii_case(b"STORE") || a.eq_ignore_ascii_case(b"STOREDIST")
    })?;
    Some(at + 1).filter(|&i| i < n)
}
