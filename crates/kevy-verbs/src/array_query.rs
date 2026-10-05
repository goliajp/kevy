//! The array commands that compute over a span: `AROP` (a sum, a minimum,
//! a maximum, a bitwise fold or a count) and `ARGREP` (the indices whose
//! values match), plus `ARINFO`.
//!
//! `AROP` reads each value as Redis does (`array_num`) and sums in x87
//! extended precision, in the order the span is walked, printing the
//! result with 17 significant digits — the arithmetic Redis does, so the
//! same values give the same text.

use kevy_num::{LongDouble, LongDoubleSum};
use kevy_resp::{
    ArgvView, encode_array_len, encode_bulk, encode_error, encode_integer, encode_null_bulk,
};
use kevy_store::{ArrayData, ArrayValue, Store, array_text};

use crate::Effect;
use crate::args::arg_i64;
use crate::array::{INVALID_INDEX, emit_u64, index};
use crate::array_re::Re;
use crate::reply::{store_err, wrong_args};

/// One command of this group; `None` = not in the group.
pub(crate) fn exec<A: ArgvView + ?Sized>(
    cmd: &[u8],
    store: &mut Store,
    args: &A,
    out: &mut Vec<u8>,
) -> Option<Effect> {
    let (name, arity_ok) = match cmd {
        b"AROP" => ("arop", args.len() >= 5),
        b"ARGREP" => ("argrep", args.len() >= 6),
        b"ARINFO" => ("arinfo", args.len() >= 2),
        _ => return None,
    };
    if !arity_ok {
        wrong_args(out, name);
        return Some(Effect::Unchanged);
    }
    match cmd {
        b"AROP" => arop(store, args, out),
        b"ARGREP" => argrep(store, args, out),
        _ => arinfo(store, args, out),
    }
    Some(Effect::Read)
}

/// What `AROP` computes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Sum,
    Min,
    Max,
    And,
    Or,
    Xor,
    Used,
    Match,
}

fn op_of(b: &[u8]) -> Option<Op> {
    const OPS: [(&[u8], Op); 8] = [
        (b"SUM", Op::Sum),
        (b"MIN", Op::Min),
        (b"MAX", Op::Max),
        (b"AND", Op::And),
        (b"OR", Op::Or),
        (b"XOR", Op::Xor),
        (b"USED", Op::Used),
        (b"MATCH", Op::Match),
    ];
    OPS.iter().find(|(n, _)| b.eq_ignore_ascii_case(n)).map(|&(_, op)| op)
}

/// `AROP key a b op [value]`.
fn arop<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) {
    let Some((a, b)) = index(&args[2]).zip(index(&args[3])) else {
        return encode_error(out, INVALID_INDEX);
    };
    let Some(op) = op_of(&args[4]) else { return encode_error(out, "ERR unknown operation") };
    match (op == Op::Match, args.len()) {
        (true, 6) | (false, 5) => {}
        (true, _) => return encode_error(out, "ERR MATCH requires a value argument"),
        (false, _) => return wrong_args(out, "arop"),
    }
    let arr = match store.array(&args[1]) {
        Ok(arr) => arr,
        Err(e) => return store_err(out, e),
    };
    let Some(arr) = arr else {
        return match op {
            Op::Used | Op::Match => encode_integer(out, 0),
            _ => encode_null_bulk(out),
        };
    };
    // ascending from a, or descending from a when a is above b
    let vals = arr.values(a.min(b), a.max(b));
    let want = (op == Op::Match).then(|| &args[5][..]);
    if a <= b { fold(op, vals, want, out) } else { fold(op, vals.rev(), want, out) }
}

/// `op` over `vals` in their order; `want` is `MATCH`'s value.
fn fold<'a>(
    op: Op,
    vals: impl Iterator<Item = ArrayValue<'a>>,
    want: Option<&[u8]>,
    out: &mut Vec<u8>,
) {
    match op {
        Op::Used => emit_u64(out, vals.count() as u64),
        Op::Match => {
            let mut text = Vec::new();
            let same = vals.filter(|&v| Some(array_text(v, &mut text)) == want).count();
            emit_u64(out, same as u64);
        }
        Op::And | Op::Or | Op::Xor => match int_fold(op, vals) {
            Some(n) => encode_integer(out, n),
            None => encode_null_bulk(out),
        },
        Op::Sum => {
            let mut sum = LongDoubleSum::new();
            vals.for_each(|v| match v {
                ArrayValue::Int(n) => sum.add_i64(n),
                ArrayValue::Real { value, .. } => sum.add_f64(value),
                bytes => {
                    if let Some((x, _)) = crate::array_num::number(bytes) {
                        sum.add(x);
                    }
                }
            });
            emit_real(out, sum.total());
        }
        _ => {
            let nums = vals.filter_map(|v| crate::array_num::number(v).map(|(x, _)| x));
            emit_real(out, real_fold(op, nums));
        }
    }
}

/// `AND`, `OR` or `XOR` over the values that are numbers inside `i64`,
/// each cut toward zero; `None` when there is none.
fn int_fold<'a>(op: Op, vals: impl Iterator<Item = ArrayValue<'a>>) -> Option<i64> {
    // the value itself must lie inside i64 before it is cut, so
    // 9223372036854775807.5 is skipped though it cuts to i64::MAX
    let (lo, hi) = (LongDouble::from_i64(i64::MIN), LongDouble::from_i64(i64::MAX));
    let inside = |x: &LongDouble| {
        x.compare(&lo).is_some_and(|o| o.is_ge()) && x.compare(&hi).is_some_and(|o| o.is_le())
    };
    let ints = vals.filter_map(|v| match crate::array_num::number(v)? {
        (x, true) => x.trunc_i64(),
        (x, false) => Some(x).filter(inside)?.trunc_i64(),
    });
    match op {
        Op::And => ints.reduce(|x, y| x & y),
        Op::Or => ints.reduce(|x, y| x | y),
        _ => ints.reduce(|x, y| x ^ y),
    }
}

/// The minimum or maximum of `nums`; equal values keep the first seen.
fn real_fold(op: Op, nums: impl Iterator<Item = LongDouble>) -> Option<LongDouble> {
    use core::cmp::Ordering::{Greater, Less};
    nums.reduce(|acc, x| match op {
        Op::Min if x.compare(&acc) == Some(Less) => x,
        Op::Max if x.compare(&acc) == Some(Greater) => x,
        _ => acc,
    })
}

/// `%.17Lg`, a NaN as `nan` whatever its sign; nil when nothing was read.
fn emit_real(out: &mut Vec<u8>, v: Option<LongDouble>) {
    let Some(v) = v else { return encode_null_bulk(out) };
    if v.compare(&v).is_none() {
        return encode_bulk(out, b"nan");
    }
    let mut text = Vec::new();
    v.write_general(&mut text, 17);
    encode_bulk(out, &text);
}

/// One `ARGREP` predicate.
enum Pred {
    Exact(Vec<u8>),
    Contains(Vec<u8>),
    Glob(Vec<u8>),
    Re(Vec<u8>),
}

/// A compiled predicate.
enum Test {
    Exact(Vec<u8>),
    Contains(Vec<u8>),
    Glob(Vec<u8>),
    Re(Re),
}

/// A span end: an index, or `-` (0) / `+` (the highest index set).
#[derive(Clone, Copy)]
enum End {
    At(u64),
    Top,
}

fn end_of(b: &[u8]) -> Option<End> {
    match b {
        b"-" => Some(End::At(0)),
        b"+" => Some(End::Top),
        _ => index(b).map(End::At),
    }
}

/// `ARGREP`'s options once read.
struct Grep {
    preds: Vec<Pred>,
    all: bool,
    limit: usize,
    values: bool,
    nocase: bool,
}

/// Read the keywords after the span; the error reply's text on a bad one.
fn grep_opts<A: ArgvView + ?Sized>(args: &A) -> Result<Grep, &'static str> {
    let mut g =
        Grep { preds: Vec::new(), all: false, limit: usize::MAX, values: false, nocase: false };
    let mut i = 4;
    while i < args.len() {
        let kw = args[i].to_ascii_uppercase();
        let val = args.get(i + 1).map(<[u8]>::to_vec);
        let takes = matches!(&kw[..], b"EXACT" | b"MATCH" | b"GLOB" | b"RE" | b"LIMIT");
        if takes && val.is_none() {
            return Err("ERR syntax error");
        }
        match &kw[..] {
            b"EXACT" => g.preds.push(Pred::Exact(val.expect("checked"))),
            b"MATCH" => g.preds.push(Pred::Contains(val.expect("checked"))),
            b"GLOB" => g.preds.push(Pred::Glob(val.expect("checked"))),
            b"RE" => g.preds.push(Pred::Re(val.expect("checked"))),
            b"LIMIT" => match arg_i64(&args[i + 1]) {
                None => return Err("ERR value is not an integer or out of range"),
                Some(n) if n <= 0 => return Err("ERR LIMIT must be positive"),
                Some(n) => g.limit = usize::try_from(n).unwrap_or(usize::MAX),
            },
            b"AND" => g.all = true,
            b"OR" => g.all = false,
            b"WITHVALUES" => g.values = true,
            b"NOCASE" => g.nocase = true,
            _ => return Err("ERR syntax error"),
        }
        i += if takes { 2 } else { 1 };
    }
    if g.preds.is_empty() {
        return Err("ERR syntax error");
    }
    Ok(g)
}

/// The predicates compiled; the error reply's text when a pattern fails.
fn compile(g: &mut Grep) -> Result<Vec<Test>, String> {
    let mut tests = Vec::with_capacity(g.preds.len());
    for p in g.preds.drain(..) {
        tests.push(match p {
            Pred::Exact(v) => Test::Exact(v),
            Pred::Contains(v) => Test::Contains(v),
            Pred::Glob(v) => Test::Glob(v),
            Pred::Re(v) => Test::Re(Re::compile(&v, g.nocase)?),
        });
    }
    Ok(tests)
}

/// Whether `v` passes `t`.
fn passes(t: &Test, v: &[u8], nocase: bool) -> bool {
    let same = |a: &[u8], b: &[u8]| if nocase { a.eq_ignore_ascii_case(b) } else { a == b };
    match t {
        Test::Exact(x) => same(v, x),
        Test::Contains(x) => contains(v, x, nocase),
        Test::Glob(p) if nocase => kevy_store::glob_match_nocase(p, v),
        Test::Glob(p) => kevy_store::glob_match(p, v),
        Test::Re(re) => re.is_match(v),
    }
}

/// Whether `needle` occurs in `hay`, ASCII case folded when `nocase`. The
/// values are short, so candidates are found by the first byte and checked
/// a byte at a time, without a library compare per position.
fn contains(hay: &[u8], needle: &[u8], nocase: bool) -> bool {
    let Some((&first, rest)) = needle.split_first() else { return true };
    if hay.len() < needle.len() {
        return false;
    }
    let fold = |c: u8| if nocase { c.to_ascii_lowercase() } else { c };
    let first = fold(first);
    (0..=hay.len() - needle.len()).any(|i| {
        fold(hay[i]) == first && rest.iter().zip(&hay[i + 1..]).all(|(&a, &b)| fold(a) == fold(b))
    })
}

/// `ARGREP key a b pred value … [AND|OR] [LIMIT n] [WITHVALUES] [NOCASE]`.
fn argrep<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) {
    let Some((a, b)) = end_of(&args[2]).zip(end_of(&args[3])) else {
        return encode_error(out, INVALID_INDEX);
    };
    let mut g = match grep_opts(args) {
        Ok(g) => g,
        Err(msg) => return encode_error(out, msg),
    };
    let tests = match compile(&mut g) {
        Ok(t) => t,
        Err(msg) => return encode_error(out, &msg),
    };
    let arr = match store.array(&args[1]) {
        Ok(Some(arr)) => arr,
        Ok(None) => return encode_array_len(out, 0),
        Err(e) => return store_err(out, e),
    };
    let top = arr.len().saturating_sub(1);
    let at = |e: End| match e {
        End::At(i) => i,
        End::Top => top,
    };
    let (a, b) = (at(a), at(b));
    let mut text = Vec::new();
    let mut hit = |v: ArrayValue<'_>| {
        let v = array_text(v, &mut text);
        let mut each = tests.iter().map(|t| passes(t, v, g.nocase));
        if g.all { each.all(|x| x) } else { each.any(|x| x) }
    };
    let found: Vec<(u64, ArrayValue<'_>)> = if a <= b {
        arr.range(a, b).filter(|&(_, v)| hit(v)).take(g.limit).collect()
    } else {
        arr.range(b, a).rev().filter(|&(_, v)| hit(v)).take(g.limit).collect()
    };
    encode_array_len(out, found.len() as i64);
    for (i, v) in found {
        if g.values {
            encode_array_len(out, 2);
            emit_u64(out, i);
            encode_bulk(out, array_text(v, &mut text));
        } else {
            emit_u64(out, i);
        }
    }
}

/// `ARINFO key [FULL]`: the counts Redis reports, then the array's
/// layout as kevy holds it — chunks of [`kevy_store::ARRAY_CHUNK_SLOTS`] slots
/// (Redis's slices), all of one packed kind, with no super directory.
fn arinfo<A: ArgvView + ?Sized>(store: &mut Store, args: &A, out: &mut Vec<u8>) {
    let full = match args.len() {
        2 => false,
        3 if args[2].eq_ignore_ascii_case(b"FULL") => true,
        _ => return encode_error(out, "ERR syntax error"),
    };
    let arr: &ArrayData = match store.array(&args[1]) {
        Ok(Some(arr)) => arr,
        Ok(None) => return encode_error(out, "ERR no such key"),
        Err(e) => return store_err(out, e),
    };
    let chunks = arr.chunks() as u64;
    encode_array_len(out, if full { 24 } else { 14 });
    let mut field = |name: &str, v: u64| {
        encode_bulk(out, name.as_bytes());
        emit_u64(out, v);
    };
    field("count", arr.count());
    field("len", arr.len());
    // a cursor at u64::MAX has no next index; Redis reports 0
    field("next-insert-index", if arr.cursor() == u64::MAX { 0 } else { arr.cursor() });
    field("slices", chunks);
    field("directory-size", chunks);
    field("super-dir-entries", 0);
    field("slice-size", kevy_store::ARRAY_CHUNK_SLOTS);
    if full {
        field("dense-slices", 0);
        field("sparse-slices", chunks);
        for (name, v) in [
            ("avg-dense-size", 0.0),
            ("avg-dense-fill", 0.0),
            ("avg-sparse-size", arr.count() as f64 / chunks as f64),
        ] {
            encode_bulk(out, name.as_bytes());
            let mut text = Vec::new();
            kevy_resp::write_double(&mut text, v);
            encode_bulk(out, &text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::contains;

    #[test]
    fn substrings_by_first_byte_then_the_rest() {
        let found = |h: &str, n: &str, nocase| contains(h.as_bytes(), n.as_bytes(), nocase);
        assert!(found("abc", "", false), "the empty needle is everywhere");
        assert!(found("", "", false));
        assert!(!found("ab", "abc", false));
        assert!(found("xxabc", "abc", false), "at the very end");
        assert!(found("abc", "abc", false));
        assert!(found("aab", "ab", false), "after a false start on the same byte");
        assert!(!found("aXbc", "abc", false));
        assert!(!found("ABC", "abc", false));
        assert!(found("xABc", "abC", true));
        assert!(!found("a\0c", "abc", true));
        // bytes outside ASCII compare as they are, folded or not
        assert!(found("\u{e9}t\u{e9}", "\u{e9}", true));
        assert!(!found("\u{c9}", "\u{e9}", true));
    }
}
