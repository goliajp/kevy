//! Arrays: values at sparse `u64` indices, with an insert cursor.
//!
//! `complexity` describes this engine: an array is chunks of 256 slots
//! with occupancy bitmaps, found through a directory of leaves (`C` below
//! is the number of chunks), so a walk over a span costs the values
//! present, not the span's width.

use super::flags::*;
use super::{VerbMeta, v};

#[rustfmt::skip]
pub(super) const ROWS: &[VerbMeta] = &[
    v("ARCOUNT",     "array", 2,  R, "Return the number of indices holding a value.", "7.6.0", "ARCOUNT key",
      "O(1)",
      "full"),
    v("ARDEL",       "array", -3, W, "Clear values at indices; the key goes with its last value.", "7.6.0", "ARDEL key index [index ...]",
      "O(N log C) for N indices",
      "full"),
    v("ARDELRANGE",  "array", -4, W, "Clear every value in one or more inclusive index ranges.", "7.6.0", "ARDELRANGE key start end [start end ...]",
      "O(C' + M) for the C' chunks touched and the M values removed, whatever the width of the ranges",
      "full"),
    v("ARGET",       "array", 3,  R, "Return the value at an index.", "7.6.0", "ARGET key index",
      "O(1) when the chunks are contiguous, otherwise O(log C)",
      "full"),
    v("ARGETRANGE",  "array", 4,  R, "Return every index of a range, nil where empty, descending when start > end.", "7.6.0", "ARGETRANGE key start end",
      "O(log C + W) for a range W wide, at most 1000000",
      "full"),
    v("ARGREP",      "array", -6, R, "Return the indices in a range whose values match EXACT, MATCH, GLOB or RE predicates.", "7.6.0", "ARGREP key start end EXACT|MATCH|GLOB|RE pattern [EXACT|MATCH|GLOB|RE pattern ...] [AND | OR] [LIMIT count] [WITHVALUES] [NOCASE]",
      "O(log C + E·P) for E values present in the range and P the cost of the predicates on one value; a regular expression costs time linear in the value's length times the pattern's size",
      "differs: a pattern that makes Redis 8.10 abort (an open-ended count followed by approximate-matching settings, such as a{2,-}) is answered, read as a{2,}"),
    v("ARINFO",      "array", -2, R, "Return the array's counts and layout.", "7.6.0", "ARINFO key [FULL]",
      "O(1)",
      "differs: count, len and next-insert-index as Redis; slices, directory-size, super-dir-entries and slice-size describe this engine's layout (chunks of 256 slots, no super directory), and FULL reports every chunk as sparse"),
    v("ARINSERT",    "array", -3, W, "Write values at the cursor and move it past them.", "7.6.0", "ARINSERT key value [value ...]",
      "O(N log C) for N values",
      "full"),
    v("ARLASTITEMS", "array", -3, R, "Return the values at the last count positions before the cursor.", "7.6.0", "ARLASTITEMS key count [REV]",
      "O(N log C) for N positions",
      "full"),
    v("ARLEN",       "array", 2,  R, "Return the highest index holding a value, plus one.", "7.6.0", "ARLEN key",
      "O(1)",
      "full"),
    v("ARMGET",      "array", -3, R, "Return the values at several indices.", "7.6.0", "ARMGET key index [index ...]",
      "O(N log C) for N indices",
      "full"),
    v("ARMSET",      "array", -4, W, "Set several index and value pairs.", "7.6.0", "ARMSET key index value [index value ...]",
      "O(N log C) for N pairs",
      "full"),
    v("ARNEXT",      "array", 2,  R, "Return the index the next ARINSERT writes.", "7.6.0", "ARNEXT key",
      "O(1)",
      "full"),
    v("AROP",        "array", -5, R, "Sum, minimum, maximum, bitwise fold or count of the values in a range.", "7.6.0", "AROP key start end SUM|MIN|MAX|AND|OR|XOR|USED|MATCH [value]",
      "O(log C + E) for E values present in the range",
      "full"),
    v("ARRING",      "array", -4, W, "Keep the array a ring of a size and write values at the cursor, wrapping it.", "7.6.0", "ARRING key size value [value ...]",
      "O(M log C) for M values; a change of ring size first rewrites the array, O(K log K) for the K values kept",
      "full"),
    v("ARSCAN",      "array", -4, R, "Return the index and value pairs present in a range.", "7.6.0", "ARSCAN key start end [LIMIT count]",
      "O(log C + E) for E values returned",
      "full"),
    v("ARSEEK",      "array", 3,  W, "Move the cursor of an existing array.", "7.6.0", "ARSEEK key index",
      "O(1)",
      "full"),
    v("ARSET",       "array", -4, W, "Write values at consecutive indices from a start.", "7.6.0", "ARSET key index value [value ...]",
      "O(N log C) for N values",
      "full"),
];
