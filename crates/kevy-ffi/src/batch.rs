//! Batch SET (RESP-free bulk write) — the amortized-write analog of
//! `kevy_set`.
//!
//! `kevy_set` crosses the FFI boundary once per key, so a bulk load (an
//! RDS on-ramp, "one row → many derived keys", a tight write loop) pays that
//! crossing N times — the cost a language binding cannot avoid per call.
//! `kevy_set_many` applies N sets in one crossing: N store inserts, AOF
//! appends buffered exactly as `kevy_set` does (the EverySec/Always policy
//! still governs the fsync — durability is unchanged).

use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::KevyDb;

/// Apply `n` SETs in a single call. `keys[i]` points at `key_lens[i]`
/// readable bytes and `vals[i]` at `val_lens[i]`. Returns 0 on success, -1 on
/// a null argument or a set the store refused, -2 if the engine panicked.
/// The sets are applied in order and are not a transaction: on -1 or -2
/// the ones before the failing one stay applied.
///
/// Durability is identical to `kevy_set` (each set appends to the AOF; the
/// EverySec/Always policy governs the fsync). The win is amortizing the
/// per-call boundary crossing a binding otherwise pays once per key.
///
/// ```
/// use kevy_ffi::{KevyBuf, kevy_buf_free, kevy_close, kevy_get, kevy_open_mem, kevy_set_many};
///
/// let db = kevy_open_mem();
/// let (keys, vals): ([&[u8]; 2], [&[u8]; 2]) = ([b"a", b"b"], [b"1", b"22"]);
/// let kp: Vec<*const u8> = keys.iter().map(|k| k.as_ptr()).collect();
/// let kl: Vec<usize> = keys.iter().map(|k| k.len()).collect();
/// let vp: Vec<*const u8> = vals.iter().map(|v| v.as_ptr()).collect();
/// let vl: Vec<usize> = vals.iter().map(|v| v.len()).collect();
/// let mut out = KevyBuf { ptr: std::ptr::null_mut(), len: 0, cap: 0 };
/// // SAFETY: `db` is live; each array holds 2 entries pointing into `keys`
/// // and `vals`; the buffer is read before its single free; `db` is
/// // closed once.
/// unsafe {
///     assert_eq!(kevy_set_many(db, 2, kp.as_ptr(), kl.as_ptr(), vp.as_ptr(), vl.as_ptr()), 0);
///     assert_eq!(kevy_get(db, b"b".as_ptr(), 1, &mut out), 1);
///     assert_eq!(std::slice::from_raw_parts(out.ptr, out.len), b"22");
///     kevy_buf_free(out.ptr, out.len, out.cap);
///     kevy_close(db);
/// }
/// ```
///
/// # Safety
/// When `n > 0`, `keys`, `key_lens`, `vals`, `val_lens` must each point at `n`
/// readable elements; each `keys[i]` must point at `key_lens[i]` readable
/// bytes and each `vals[i]` at `val_lens[i]`. `db` must be a live handle from
/// `kevy_open*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kevy_set_many(
    db: *mut KevyDb,
    n: usize,
    keys: *const *const u8,
    key_lens: *const usize,
    vals: *const *const u8,
    val_lens: *const usize,
) -> i32 {
    if db.is_null() {
        return -1;
    }
    if n == 0 {
        return 0;
    }
    if keys.is_null() || key_lens.is_null() || vals.is_null() || val_lens.is_null() {
        return -1;
    }
    // SAFETY: checked non-null above; the contract requires a live `kevy_open*` handle.
    let store = unsafe { &(*db).store };
    let done = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the `# Safety` contract above covers this pointer/length pair.
        let keys = unsafe { std::slice::from_raw_parts(keys, n) };
        // SAFETY: the `# Safety` contract above covers this pointer/length pair.
        let key_lens = unsafe { std::slice::from_raw_parts(key_lens, n) };
        // SAFETY: the `# Safety` contract above covers this pointer/length pair.
        let vals = unsafe { std::slice::from_raw_parts(vals, n) };
        // SAFETY: the `# Safety` contract above covers this pointer/length pair.
        let val_lens = unsafe { std::slice::from_raw_parts(val_lens, n) };
        for i in 0..n {
            if keys[i].is_null() || vals[i].is_null() {
                return Err(());
            }
            // SAFETY: same contract, this element's own pointer and length.
            let k = unsafe { std::slice::from_raw_parts(keys[i], key_lens[i]) };
            // SAFETY: same contract, this element's own pointer and length.
            let v = unsafe { std::slice::from_raw_parts(vals[i], val_lens[i]) };
            store.set(k, v).map_err(|_| ())?;
        }
        Ok(())
    }));
    match done {
        Ok(Ok(())) => 0,
        Ok(Err(())) => -1,
        Err(_) => -2,
    }
}
