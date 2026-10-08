//! The table-row write stamp records: `XINTERNAL.CLOCK`, which dates the
//! writes after it, and `XINTERNAL.STAMPS`, which a rewritten log ends
//! with.

use kevy_resp::ArgvView;
use kevy_store::Store;

/// `XINTERNAL.CLOCK ms [PREFIXES prefix…]`: the stamped prefixes when
/// carried, then the clock the writes after it are stamped with.
pub(crate) fn apply_clock<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) {
    let ms = args.get(1).and_then(crate::args::arg_u64);
    let carried = args.len() > 2;
    let tagged = args.get(2).is_some_and(|t| t.eq_ignore_ascii_case(b"PREFIXES"));
    let Some(ms) = ms.filter(|_| !carried || tagged) else {
        kevy_resp::encode_error(out, "ERR malformed internal clock record");
        return;
    };
    if carried {
        store.set_stamped_prefixes((3..args.len()).map(|i| args[i].to_vec()).collect());
    }
    store.set_stamp_clock(u32::try_from(ms / 1000).unwrap_or(u32::MAX));
    kevy_resp::encode_simple_string(out, "OK");
}

/// `XINTERNAL.STAMPS key secs [key secs …]`: each row's write stamp as a
/// rewritten log recorded it.
pub(crate) fn apply_stamps<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) {
    if args.len().is_multiple_of(2) {
        kevy_resp::encode_error(out, "ERR malformed internal stamps record");
        return;
    }
    let mut set = 0;
    for i in (1..args.len()).step_by(2) {
        let secs = crate::args::arg_u64(&args[i + 1]).and_then(|s| u32::try_from(s).ok());
        if let Some(secs) = secs
            && store.set_row_stamp(&args[i], secs)
        {
            set += 1;
        }
    }
    kevy_resp::encode_integer(out, set);
}
