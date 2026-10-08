//! Distance metrics and the wire vector format.
//!
//! # One direction for every metric
//!
//! Every variant scores **smaller = closer**, which is why cosine is stored as
//! `1 - cos` and inner product as `-dot`. One ascending merge then serves all
//! three, and no call site has to remember which metric runs backwards — the
//! kind of detail that is right in the code and wrong in someone's head six
//! months later.
//!
//! # Wire format
//!
//! A vector arrives as `dim * 4` bytes, little-endian `f32`. Two rules, both
//! enforced by `parse_vector`:
//!
//! - **A wrong length is rejected, never truncated or padded.** A vector of
//!   the wrong dimension is a caller error, and silently reshaping it would
//!   put a meaningless point into the index that nothing could later explain.
//! - **Non-finite values are rejected.** A NaN inside a distance makes the
//!   comparison non-transitive, and a non-transitive comparison in a graph
//!   search does not give a wrong answer, it gives an inconsistent one.
//!
//! `csv:1.0,2.0,3.0` is accepted as a debugging form under the same rules.
//!
//! # Dispatch
//!
//! On x86_64 the kernels have an AVX2+FMA path chosen once and cached in an
//! atomic, because `is_x86_feature_detected!` is not free and this sits on the
//! search path. Everywhere else the scalar lane form is what the autovectoriser
//! already handles well.

/// Distance metric. Scores are "smaller = closer" for every variant
/// (cosine → `1 - cos`, ip → `-dot`), so one ascending merge works.
/// Each variant's number is fixed, since stored catalogs keep it.
///
/// # Examples
///
/// ```
/// use kevy_vector::Distance;
/// // The wire spellings a declaration may use, and the tag reported back.
/// assert_eq!(Distance::parse(b"cosine"), Some(Distance::Cosine));
/// assert_eq!(Distance::parse(b"L2"), Some(Distance::L2), "case-insensitive");
/// assert_eq!(Distance::Ip.tag(), "ip");
/// assert_eq!(Distance::parse(b"manhattan"), None, "refused, not defaulted");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Distance {
    /// Cosine distance (vectors pre-normalized at insert).
    ///
    /// Direction only: a long vector and a short one pointing the same
    /// way are equally close.
    ///
    /// ```
    /// use kevy_vector::{Distance, Hnsw, HnswParams};
    /// let mut h = Hnsw::new(2, HnswParams::default().with_distance(Distance::Cosine));
    /// h.apply(b"long", Some(vec![100.0, 1.0]));
    /// h.apply(b"diagonal", Some(vec![1.0, 1.0]));
    /// let hit = h.knn(&[1.0, 0.0], 1, 16);
    /// assert_eq!(hit[0].0, b"long", "same direction wins, whatever the length");
    /// assert!(hit[0].1 < 0.01, "score is 1 - cos");
    /// ```
    #[default]
    Cosine = 0,
    /// Squared euclidean.
    ///
    /// ```
    /// use kevy_vector::{Distance, Hnsw, HnswParams};
    /// let mut h = Hnsw::new(2, HnswParams::default().with_distance(Distance::L2));
    /// h.apply(b"long", Some(vec![100.0, 0.0]));
    /// h.apply(b"diagonal", Some(vec![1.0, 1.0]));
    /// let hit = h.knn(&[1.0, 0.0], 1, 16);
    /// // Position matters: the nearby point wins, at squared distance 1.
    /// assert_eq!(hit[0].0, b"diagonal");
    /// assert_eq!(hit[0].1, 1.0);
    /// ```
    L2 = 1,
    /// Negative inner product.
    ///
    /// ```
    /// use kevy_vector::{Distance, Hnsw, HnswParams};
    /// let mut h = Hnsw::new(2, HnswParams::default().with_distance(Distance::Ip));
    /// h.apply(b"small", Some(vec![1.0, 0.0]));
    /// h.apply(b"large", Some(vec![5.0, 0.0]));
    /// let hit = h.knn(&[1.0, 0.0], 1, 16);
    /// // Magnitude counts: the larger dot product is the smaller score.
    /// assert_eq!(hit[0].0, b"large");
    /// assert_eq!(hit[0].1, -5.0);
    /// ```
    Ip = 2,
}

impl Distance {
    /// The name `DISTANCE` takes and [`Self::parse`] reads back. Stored
    /// forms use the variant's number instead (`Cosine = 0`, `L2 = 1`,
    /// `Ip = 2`, fixed).
    /// # Examples
    ///
    /// ```
    /// use kevy_vector::Distance;
    /// assert_eq!((Distance::Cosine as u8, Distance::L2 as u8, Distance::Ip as u8), (0, 1, 2));
    /// for d in [Distance::Cosine, Distance::L2, Distance::Ip] {
    ///     assert_eq!(Distance::parse(d.tag().as_bytes()), Some(d));
    /// }
    /// ```
    pub fn tag(self) -> &'static str {
        match self {
            Distance::Cosine => "cosine",
            Distance::L2 => "l2",
            Distance::Ip => "ip",
        }
    }

    /// Parse a tag (ASCII case-insensitive).
    /// # Examples
    ///
    /// ```
    /// use kevy_vector::Distance;
    /// assert_eq!(Distance::parse(b"COSINE"), Some(Distance::Cosine));
    /// // An unknown metric is None. A declaration that names one is
    /// // refused rather than quietly served with a different distance.
    /// assert_eq!(Distance::parse(b""), None);
    /// assert_eq!(Distance::parse(b"euclidean"), None);
    /// ```
    pub fn parse(raw: &[u8]) -> Option<Distance> {
        if raw.eq_ignore_ascii_case(b"cosine") {
            Some(Distance::Cosine)
        } else if raw.eq_ignore_ascii_case(b"l2") {
            Some(Distance::L2)
        } else if raw.eq_ignore_ascii_case(b"ip") {
            Some(Distance::Ip)
        } else {
            None
        }
    }

    /// Distance between two prepared vectors (see [`prepare`]).
    #[inline]
    pub(crate) fn eval(self, a: &[f32], b: &[f32]) -> f32 {
        #[cfg(feature = "count-distances")]
        crate::count::bump();
        match self {
            // prepared cosine vectors are unit length → 1 - dot
            Distance::Cosine => 1.0 - dot(a, b),
            Distance::L2 => l2(a, b),
            Distance::Ip => -dot(a, b),
        }
    }

    /// Normalize a vector into its stored/query form (cosine only).
    pub(crate) fn prepare(self, v: &mut [f32]) {
        if self == Distance::Cosine {
            let norm = dot(v, v).sqrt();
            if norm > 0.0 {
                for x in v.iter_mut() {
                    *x /= norm;
                }
            }
        }
    }
}

// A single-accumulator float reduction is a loop-carried dependency
// the compiler may NOT reassociate — it compiles to a SCALAR add
// chain. Eight independent lanes let it auto-vectorize at whatever
// SIMD width the target enables (perf-record put the distance kernel
// inside the 65% beam-search dominator on the KNN shape).
//
// The portable baseline vectorizes at the DEFAULT target width
// (SSE2 on x86_64) — still 48% of the KNN shape. On x86_64 a
// runtime-dispatched AVX2+FMA clone of the SAME loops doubles the
// lane width (the hnswlib/VecSim pattern): `#[target_feature]`
// recompiles the body at the wider ISA, and the one-time
// `is_x86_feature_detected!` gate makes the call sound.
#[cfg(target_arch = "x86_64")]
mod avx {
    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn dot(a: &[f32], b: &[f32]) -> f32 {
        super::dot_lanes(a, b)
    }

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn l2(a: &[f32], b: &[f32]) -> f32 {
        super::l2_lanes(a, b)
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn has_avx2() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    static STATE: AtomicU8 = AtomicU8::new(0);
    match STATE.load(Ordering::Relaxed) {
        0 => {
            let yes = std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma");
            STATE.store(if yes { 2 } else { 1 }, Ordering::Relaxed);
            yes
        }
        s => s == 2,
    }
}

#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if has_avx2() {
        // SAFETY: gated on runtime AVX2+FMA detection.
        return unsafe { avx::dot(a, b) };
    }
    dot_lanes(a, b)
}

#[inline]
fn l2(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if has_avx2() {
        // SAFETY: gated on runtime AVX2+FMA detection.
        return unsafe { avx::l2(a, b) };
    }
    l2_lanes(a, b)
}

// inline(always): innermost distance kernel on the HNSW search hot path;
// the call sites are tiny wrappers whose whole point is this loop.
#[allow(clippy::inline_always)]
#[inline(always)]
fn dot_lanes(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let (ac, ar) = a.split_at(a.len() - a.len() % 8);
    let (bc, br) = b.split_at(ac.len().min(b.len()));
    for (ca, cb) in ac.as_chunks::<8>().0.iter().zip(bc.as_chunks::<8>().0) {
        for i in 0..8 {
            acc[i] += ca[i] * cb[i];
        }
    }
    let mut s: f32 = acc.iter().sum();
    for (x, y) in ar.iter().zip(br) {
        s += x * y;
    }
    s
}

// inline(always): same hot-path rationale as `dot_lanes`.
#[allow(clippy::inline_always)]
#[inline(always)]
fn l2_lanes(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let (ac, ar) = a.split_at(a.len() - a.len() % 8);
    let (bc, br) = b.split_at(ac.len().min(b.len()));
    for (ca, cb) in ac.as_chunks::<8>().0.iter().zip(bc.as_chunks::<8>().0) {
        for i in 0..8 {
            let d = ca[i] - cb[i];
            acc[i] += d * d;
        }
    }
    let mut s: f32 = acc.iter().sum();
    for (x, y) in ar.iter().zip(br) {
        let d = x - y;
        s += d * d;
    }
    s
}

/// Decode a wire vector: raw f32 LE bytes (`len == dim*4`), or the
/// debug form `csv:1.0,2.5,…`. `None` on any mismatch.
/// # Examples
///
/// ```
/// use kevy_vector::parse_vector;
/// // The wire form is little-endian f32, `dim` of them exactly.
/// let mut raw = Vec::new();
/// for v in [1.0f32, 2.0, 3.0] { raw.extend_from_slice(&v.to_le_bytes()); }
/// assert_eq!(parse_vector(&raw, 3), Some(vec![1.0, 2.0, 3.0]));
///
/// // A wrong length is None — never a truncated or padded vector.
/// assert_eq!(parse_vector(&raw, 2), None);
/// assert_eq!(parse_vector(&raw, 4), None);
///
/// // The debug form is accepted too.
/// assert_eq!(parse_vector(b"csv:1.0,2.0,3.0", 3), Some(vec![1.0, 2.0, 3.0]));
/// ```
pub fn parse_vector(raw: &[u8], dim: usize) -> Option<Vec<f32>> {
    if let Some(csv) = raw.strip_prefix(b"csv:") {
        let vals: Option<Vec<f32>> = std::str::from_utf8(csv)
            .ok()?
            .split(',')
            .map(|s| s.trim().parse::<f32>().ok())
            .collect();
        let vals = vals?;
        return (vals.len() == dim && vals.iter().all(|x| x.is_finite())).then_some(vals);
    }
    if raw.len() != dim * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(dim);
    for chunk in raw.as_chunks::<4>().0 {
        let x = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if !x.is_finite() {
            return None;
        }
        out.push(x);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_smaller_is_closer() {
        let mut a = vec![1.0, 0.0];
        let mut b = vec![0.9, 0.1];
        let mut c = vec![-1.0, 0.0];
        for v in [&mut a, &mut b, &mut c] {
            Distance::Cosine.prepare(v);
        }
        assert!(Distance::Cosine.eval(&a, &b) < Distance::Cosine.eval(&a, &c));
        assert!(
            Distance::L2.eval(&[0.0, 0.0], &[1.0, 1.0])
                > Distance::L2.eval(&[0.0, 0.0], &[0.5, 0.5])
        );
        assert!(
            Distance::Ip.eval(&[1.0, 1.0], &[2.0, 2.0])
                < Distance::Ip.eval(&[1.0, 1.0], &[0.1, 0.1])
        );
    }

    #[test]
    fn wire_formats() {
        let mut raw = Vec::new();
        for x in [1.0f32, -2.5, 3.25] {
            raw.extend_from_slice(&x.to_le_bytes());
        }
        assert_eq!(parse_vector(&raw, 3), Some(vec![1.0, -2.5, 3.25]));
        assert_eq!(parse_vector(&raw, 4), None, "dim mismatch");
        assert_eq!(parse_vector(b"csv:1, 2.5, -3", 3), Some(vec![1.0, 2.5, -3.0]));
        assert_eq!(parse_vector(b"csv:1,x,3", 3), None);
        let mut nan = Vec::new();
        for x in [1.0f32, f32::NAN] {
            nan.extend_from_slice(&x.to_le_bytes());
        }
        assert_eq!(parse_vector(&nan, 2), None, "non-finite rejected");
        assert!(Distance::parse(b"COSINE") == Some(Distance::Cosine));
        assert!(Distance::parse(b"nope").is_none());
    }
}
