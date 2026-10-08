//! Reading argv tokens: verb case-folding, numbers, score bounds.
//!
//! ```
//! use kevy_verbs::args::{arg_i64, upper_verb};
//! let mut buf = [0u8; 32];
//! assert_eq!(upper_verb(b"hset", &mut buf), b"HSET");
//! // a value past i64 is not an integer, as Redis answers it
//! assert_eq!((arg_i64(b"-7"), arg_i64(b"9223372036854775808")), (Some(-7), None));
//! ```

use kevy_resp::ArgvView;
use kevy_store::ScoreBound;

/// Uppercase a verb into the caller's stack buffer, without a heap
/// allocation. A token longer than the buffer yields an empty slice,
/// which matches no verb, so it is answered as an unknown command.
///
/// ```
/// let mut buf = [0u8; 32];
/// assert_eq!(kevy_verbs::args::upper_verb(b"zAdd", &mut buf), b"ZADD");
/// assert!(kevy_verbs::args::upper_verb(&[b'x'; 33], &mut buf).is_empty());
/// ```
pub fn upper_verb<'a>(name: &[u8], buf: &'a mut [u8; 32]) -> &'a [u8] {
    let n = name.len();
    if n <= buf.len() {
        buf[..n].copy_from_slice(name);
        buf[..n].make_ascii_uppercase();
        &buf[..n]
    } else {
        &buf[..0]
    }
}

/// A decimal `i64` as Redis reads an integer argument: no `+`, no
/// leading zero and no `-0`.
///
/// ```
/// use kevy_verbs::args::arg_i64;
/// assert_eq!(arg_i64(b"-12"), Some(-12));
/// assert_eq!(arg_i64(b"0"), Some(0));
/// assert_eq!(arg_i64(b"1.5"), None);
/// for loose in [&b"07"[..], b"+7", b"-0", b" 7", b"7 ", b"", b"-", b"9223372036854775808"] {
///     assert_eq!(arg_i64(loose), None);
/// }
/// ```
#[inline]
pub fn arg_i64(b: &[u8]) -> Option<i64> {
    let digits = b.strip_prefix(b"-").unwrap_or(b);
    if !canonical_digits(digits, b.len() == digits.len()) {
        return None;
    }
    std::str::from_utf8(b).ok()?.parse().ok()
}

/// A decimal `u64`, read as [`arg_i64`] reads one, with no sign.
///
/// ```
/// use kevy_verbs::args::arg_u64;
/// assert_eq!(arg_u64(b"7"), Some(7));
/// assert_eq!(arg_u64(b"18446744073709551615"), Some(u64::MAX));
/// assert_eq!(arg_u64(b"-7"), None);
/// assert_eq!(arg_u64(b"07"), None);
/// ```
#[inline]
pub fn arg_u64(b: &[u8]) -> Option<u64> {
    if !canonical_digits(b, true) {
        return None;
    }
    std::str::from_utf8(b).ok()?.parse().ok()
}

/// Digits with no leading zero; a lone `0` only where it is unsigned.
#[inline]
fn canonical_digits(d: &[u8], unsigned: bool) -> bool {
    match d {
        [b'0'] => unsigned,
        [b'1'..=b'9', rest @ ..] => rest.len() < 20 && rest.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

/// A float argument read as Redis reads a score or an increment: the whole
/// argument one literal (hexadecimal and the `inf` spellings included),
/// with no white space, not NaN, and inside the double's range.
///
/// ```
/// use kevy_verbs::args::arg_f64;
/// assert_eq!(arg_f64(b"2.5"), Some(2.5));
/// assert_eq!(arg_f64(b"0x10"), Some(16.0));
/// assert_eq!(arg_f64(b"-inf"), Some(f64::NEG_INFINITY));
/// assert_eq!(arg_f64(b"nan"), None);
/// assert_eq!(arg_f64(b" 1"), None);
/// assert_eq!(arg_f64(b"1e400"), None);
/// ```
pub fn arg_f64(b: &[u8]) -> Option<f64> {
    if let Some(n) = short_int(b) {
        return Some(n as f64);
    }
    kevy_num::parse_exact(b)
}

/// A plain integer of at most 15 digits, which an f64 holds exactly — the
/// common score, read without the float parser. `-0` is left to it, so
/// the sign of a zero is whatever the parser makes of it.
fn short_int(b: &[u8]) -> Option<i64> {
    let (neg, digits) = match b.split_first()? {
        (b'-', rest) => (true, rest),
        (b'+', rest) => (false, rest),
        _ => (false, b),
    };
    if digits.is_empty() || digits.len() > 15 {
        return None;
    }
    let mut n: i64 = 0;
    for &d in digits {
        let d = d.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        n = n * 10 + i64::from(d);
    }
    if neg && n == 0 {
        return None;
    }
    Some(if neg { -n } else { n })
}

/// A score range bound: a leading `(` makes it exclusive. The rest is
/// read as `strtod` reads it, as Redis does here: leading white space
/// passes, an out-of-range value becomes an infinity or zero, and an
/// empty number is zero; it must all be read, and not be NaN.
///
/// ```
/// use kevy_verbs::args::parse_score_bound;
/// let b = parse_score_bound(b"(3").unwrap();
/// assert!(b.exclusive && b.value == 3.0);
/// assert_eq!(parse_score_bound(b" 1").unwrap().value, 1.0);
/// assert_eq!(parse_score_bound(b"(").unwrap().value, 0.0);
/// assert!(parse_score_bound(b"1 ").is_none());
/// ```
pub fn parse_score_bound(b: &[u8]) -> Option<ScoreBound> {
    let (exclusive, text) = match b.strip_prefix(b"(") {
        Some(rest) => (true, rest),
        None => (false, b),
    };
    let value = match short_int(text) {
        Some(n) => n as f64,
        None => {
            let s = kevy_num::strtod(text);
            if s.len != text.len() || s.value.is_nan() {
                return None;
            }
            s.value
        }
    };
    Some(if exclusive { ScoreBound::exclusive(value) } else { ScoreBound::inclusive(value) })
}

/// `args[from..]` as borrowed slices, without copying any argument.
///
/// ```
/// let argv = kevy_resp::Argv::from(vec![b"SADD".to_vec(), b"s".to_vec(), b"a".to_vec()]);
/// assert_eq!(kevy_verbs::args::rest_borrowed(&argv, 2), vec![&b"a"[..]]);
/// ```
pub fn rest_borrowed<A: ArgvView + ?Sized>(args: &A, from: usize) -> Vec<&[u8]> {
    (from..args.len()).map(|i| &args[i]).collect()
}

/// [`rest_borrowed`] handed to `f` without the list: up to 16 arguments
/// sit on the stack, so the common short command allocates nothing.
///
/// ```
/// let argv = kevy_resp::Argv::from(vec![b"SADD".to_vec(), b"s".to_vec(), b"a".to_vec(), b"b".to_vec()]);
/// assert_eq!(kevy_verbs::args::with_rest(&argv, 2, |r| r.len()), 2);
/// ```
pub fn with_rest<A: ArgvView + ?Sized, R>(
    args: &A,
    from: usize,
    f: impl FnOnce(&[&[u8]]) -> R,
) -> R {
    with_args(args, from..args.len(), f)
}

/// The arguments at `at`, borrowed, handed to `f`: on the stack for up to
/// 16 of them, a list only past that.
///
/// ```
/// let argv = kevy_resp::Argv::from(vec![b"X".to_vec(), b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);
/// let got = kevy_verbs::args::with_args(&argv, 1..3, |r| r.concat());
/// assert_eq!(got, b"ab");
/// ```
pub fn with_args<A: ArgvView + ?Sized, R>(
    args: &A,
    at: core::ops::Range<usize>,
    f: impl FnOnce(&[&[u8]]) -> R,
) -> R {
    const ON_STACK: usize = 16;
    let n = at.len();
    if n > ON_STACK {
        return f(&at.map(|i| &args[i]).collect::<Vec<&[u8]>>());
    }
    let mut buf: [&[u8]; ON_STACK] = [&[]; ON_STACK];
    for (slot, i) in buf.iter_mut().zip(at) {
        *slot = &args[i];
    }
    f(&buf[..n])
}

/// The options of `SCAN cursor [MATCH pattern] [COUNT count] [TYPE type]`.
///
/// ```
/// let argv = kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"7".to_vec(), b"MATCH".to_vec(), b"a*".to_vec()]);
/// let o = kevy_verbs::args::scan_opts(&argv).unwrap();
/// assert_eq!(o.pattern.as_deref(), Some(&b"a*"[..]));
/// assert_eq!(o.count, 10);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ScanOpts {
    /// Where to resume.
    ///
    /// ```
    /// let argv = kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"42".to_vec()]);
    /// assert_eq!(kevy_verbs::args::scan_opts(&argv)?.cursor, 42);
    /// # Ok::<(), kevy_verbs::args::ScanOptsError>(())
    /// ```
    pub cursor: u64,
    /// The work bound per call; Redis's default is 10.
    ///
    /// ```
    /// use kevy_verbs::args::scan_opts;
    /// assert_eq!(scan_opts(&kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec()]))?.count, 10);
    /// assert_eq!(scan_opts(&kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"COUNT".to_vec(), b"100".to_vec()]))?.count, 100);
    /// # Ok::<(), kevy_verbs::args::ScanOptsError>(())
    /// ```
    pub count: usize,
    /// A glob over key names.
    ///
    /// ```
    /// use kevy_verbs::args::scan_opts;
    /// assert_eq!(scan_opts(&kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec()]))?.pattern, None);
    /// let o = scan_opts(&kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"MATCH".to_vec(), b"user:*".to_vec()]))?;
    /// assert_eq!(o.pattern.as_deref(), Some(&b"user:*"[..]));
    /// # Ok::<(), kevy_verbs::args::ScanOptsError>(())
    /// ```
    pub pattern: Option<Vec<u8>>,
    /// Keep only keys of this type (`string`, `hash`, …).
    ///
    /// ```
    /// let o = kevy_verbs::args::scan_opts(&kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"TYPE".to_vec(), b"hash".to_vec()]))?;
    /// assert_eq!(o.type_filter.as_deref(), Some(&b"hash"[..]));
    /// # Ok::<(), kevy_verbs::args::ScanOptsError>(())
    /// ```
    pub type_filter: Option<Vec<u8>>,
}

/// Why [`scan_opts`] refused a `SCAN` argv.
///
/// ```
/// use kevy_verbs::args::ScanOptsError;
///
/// assert_eq!(ScanOptsError::InvalidCursor.to_string(), "invalid cursor");
/// assert_eq!(ScanOptsError::InvalidCursor.as_wire(), "ERR invalid cursor");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ScanOptsError {
    /// The cursor is not an unsigned integer.
    ///
    /// ```
    /// use kevy_verbs::args::{ScanOptsError, scan_opts};
    /// let argv = kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"-1".to_vec()]);
    /// assert_eq!(scan_opts(&argv), Err(ScanOptsError::InvalidCursor));
    /// ```
    InvalidCursor,
    /// `COUNT`'s value is not an integer.
    ///
    /// ```
    /// use kevy_verbs::args::{ScanOptsError, scan_opts};
    /// let argv = kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"COUNT".to_vec(), b"many".to_vec()]);
    /// assert_eq!(scan_opts(&argv), Err(ScanOptsError::NotInteger));
    /// ```
    NotInteger,
    /// An unknown option, an option without its value, or a `COUNT`
    /// below 1.
    ///
    /// ```
    /// use kevy_verbs::args::{ScanOptsError, scan_opts};
    /// assert_eq!(scan_opts(&kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"COUNT".to_vec(), b"0".to_vec()])), Err(ScanOptsError::Syntax));
    /// assert_eq!(scan_opts(&kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"MATCH".to_vec()])), Err(ScanOptsError::Syntax));
    /// assert_eq!(scan_opts(&kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"LIMIT".to_vec(), b"5".to_vec()])), Err(ScanOptsError::Syntax));
    /// ```
    Syntax,
    /// `NOVALUES`, which only `HSCAN` takes.
    ///
    /// ```
    /// use kevy_verbs::args::{ScanOptsError, scan_opts};
    /// let argv = kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"NOVALUES".to_vec()]);
    /// assert_eq!(scan_opts(&argv), Err(ScanOptsError::NoValues));
    /// ```
    NoValues,
}

impl ScanOptsError {
    /// The refusal as Redis words it on the wire.
    ///
    /// ```
    /// let e = kevy_verbs::args::ScanOptsError::Syntax;
    /// assert_eq!(e.as_wire(), "ERR syntax error");
    /// ```
    pub fn as_wire(&self) -> &'static str {
        match self {
            Self::InvalidCursor => "ERR invalid cursor",
            Self::NotInteger => "ERR value is not an integer or out of range",
            Self::Syntax => "ERR syntax error",
            Self::NoValues => "ERR NOVALUES option can only be used in HSCAN",
        }
    }
}

impl std::fmt::Display for ScanOptsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // the wire text without its error code
        let wire = self.as_wire();
        f.write_str(wire.split_once(' ').map_or(wire, |(_, text)| text))
    }
}

impl std::error::Error for ScanOptsError {}

/// Parse `SCAN`'s argv. [`ScanOptsError::as_wire`] words a refusal as
/// Redis does.
///
/// ```
/// let argv = kevy_resp::Argv::from(vec![b"SCAN".to_vec(), b"0".to_vec(), b"COUNT".to_vec(), b"5".to_vec()]);
/// let o = kevy_verbs::args::scan_opts(&argv)?;
/// assert_eq!((o.cursor, o.count), (0, 5));
/// # Ok::<(), kevy_verbs::args::ScanOptsError>(())
/// ```
///
/// # Errors
///
/// Returns [`ScanOptsError::InvalidCursor`] when the cursor is missing or
/// not an unsigned integer, [`ScanOptsError::NoValues`] for `NOVALUES`,
/// [`ScanOptsError::NotInteger`] for a `COUNT` that is not an integer, and
/// [`ScanOptsError::Syntax`] for an unknown option, an option without its
/// value, or a `COUNT` below 1.
pub fn scan_opts<A: ArgvView + ?Sized>(args: &A) -> Result<ScanOpts, ScanOptsError> {
    let cursor =
        args.get(1).and_then(crate::collection_scan::cursor).ok_or(ScanOptsError::InvalidCursor)?;
    let mut opts = ScanOpts { cursor, count: 10, pattern: None, type_filter: None };
    let mut i = 2;
    while i < args.len() {
        let opt = &args[i];
        if opt.eq_ignore_ascii_case(b"NOVALUES") {
            return Err(ScanOptsError::NoValues);
        }
        let Some(val) = args.get(i + 1) else {
            return Err(ScanOptsError::Syntax);
        };
        if opt.eq_ignore_ascii_case(b"MATCH") {
            opts.pattern = Some(val.to_vec());
        } else if opt.eq_ignore_ascii_case(b"COUNT") {
            let n = arg_i64(val).ok_or(ScanOptsError::NotInteger)?;
            if n < 1 {
                return Err(ScanOptsError::Syntax);
            }
            opts.count = n as usize;
        } else if opt.eq_ignore_ascii_case(b"TYPE") {
            opts.type_filter = Some(val.to_vec());
        } else {
            return Err(ScanOptsError::Syntax);
        }
        i += 2;
    }
    Ok(opts)
}

#[cfg(test)]
mod tests {
    use super::arg_f64;

    /// What the float parser alone answers.
    fn reference(b: &[u8]) -> Option<f64> {
        kevy_num::parse_exact(b)
    }

    #[test]
    fn the_integer_fast_path_answers_as_the_float_parser_does() {
        let mut cases: Vec<Vec<u8>> = [
            "0",
            "-0",
            "+0",
            "00",
            "-00",
            "7",
            "-7",
            "+7",
            "007",
            "-007",
            "123456789012345",
            "-123456789012345",
            "1234567890123456",
            "999999999999999",
            "9007199254740993",
            "",
            "-",
            "+",
            " 5",
            "5 ",
            "1e3",
            "1.5",
            "-1.5",
            "inf",
            "-inf",
            "nan",
            "5x",
            "--5",
            "0x10",
        ]
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
        for n in [1i64, 9, 10, 99, 100, 12_345, 99_999_999, 4_503_599_627_370_495] {
            cases.push(n.to_string().into_bytes());
            cases.push((-n).to_string().into_bytes());
        }
        for c in &cases {
            let (got, want) = (arg_f64(c), reference(c));
            assert_eq!(
                got.map(f64::to_bits),
                want.map(f64::to_bits),
                "{:?}",
                String::from_utf8_lossy(c)
            );
        }
    }
}
