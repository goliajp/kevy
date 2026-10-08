//! How `AROP` reads a value as a number, as Redis does. The array holds a
//! canonical integer or a canonical decimal as that number already (see
//! `kevy_store::ArrayValue`), and `AROP` computes with it as stored: such a
//! decimal enters the sum as its double (`1682.13` as
//! 1682.1300000000001…). Any other text is read as an x87 long double.

use kevy_num::LongDouble;
use kevy_store::ArrayValue;

use crate::args::arg_i64;

/// A value as `AROP` reads it: the number, and whether it is an integer
/// (which the bitwise operations then take as it is).
#[inline]
pub(crate) fn number(v: ArrayValue<'_>) -> Option<(LongDouble, bool)> {
    match v {
        ArrayValue::Int(n) => Some((LongDouble::from_i64(n), true)),
        ArrayValue::Real { value, .. } => Some((LongDouble::from(value), false)),
        ArrayValue::Bytes(b) => match arg_i64(b) {
            Some(n) => Some((LongDouble::from_i64(n), true)),
            None => LongDouble::parse_exact(b).map(|x| (x, false)),
        },
    }
}
