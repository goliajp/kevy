//! Cases that once gave a wrong answer, one test each.

use crate::{Cursor, IndexValue, Segment};

fn i(v: i64) -> IndexValue {
    IndexValue::I64(v)
}

fn f(v: f64) -> IndexValue {
    IndexValue::F64(v)
}

#[test]
fn a_cursor_below_min_cannot_walk_under_the_range() {
    let mut s = Segment::new();
    for n in 1..=100 {
        s.apply(format!("k{n}").as_bytes(), None, Some(i(n)));
    }
    let below = Cursor { value: i(10), key: b"k10".to_vec() };
    let (page, _) = s.range(&i(50), &i(100), Some(&below), 5);
    let got: Vec<_> = page.into_iter().map(|(_, v)| v).collect();
    assert_eq!(got, [i(50), i(51), i(52), i(53), i(54)]);
    // a cursor of a type that sorts before the segment's starts at min too
    let mut s = Segment::new();
    for n in 1..=10 {
        s.apply(format!("k{n}").as_bytes(), None, Some(f(n as f64)));
    }
    let other = Cursor { value: i(1), key: b"k1".to_vec() };
    let (page, _) = s.range(&f(5.0), &f(6.0), Some(&other), 5);
    assert_eq!(page.len(), 2);
}

#[test]
fn minus_zero_is_zero_and_leaves_no_ghost() {
    use crate::ValType;
    let v = |raw: &[u8]| IndexValue::coerce(ValType::F64, raw).unwrap();
    assert_eq!(v(b"-0"), f(0.0));
    assert!(matches!(v(b"-0"), IndexValue::F64(x) if x.is_sign_positive()));
    // equality follows the total order even for a stored -0.0
    assert_ne!(f(-0.0), f(0.0));
    let mut s = Segment::new();
    s.apply(b"u:1", None, Some(f(-0.0)));
    s.apply(b"u:1", Some(&f(-0.0)), Some(v(b"0")));
    s.apply(b"u:1", Some(&v(b"0")), Some(f(5.0)));
    let (page, _) = s.range(&f(-1.0), &f(1.0), None, 10);
    assert!(page.is_empty(), "u:1 still indexed near zero: {page:?}");
}

#[test]
fn a_digit_key_outside_the_prefix_keeps_the_prefixed_keys_readable() {
    use crate::{IndexKind, IndexSpec, ValType};
    let spec = IndexSpec::builder("age", "user:", IndexKind::Range, ValType::I64)
        .with_field("age")
        .build()
        .unwrap();
    let mut s = Segment::for_spec(&spec);
    s.apply(b"user:1", None, Some(i(1)));
    s.apply(b"42", None, Some(i(2)));
    assert_eq!(s.eq(&i(1), 10), vec![b"user:1".to_vec()]);
    assert_eq!(s.eq(&i(2), 10), vec![b"42".to_vec()]);
    // a prefix of digits still packs: every whole key is digits
    let spec = IndexSpec::builder("n", "12", IndexKind::Range, ValType::I64)
        .with_field("n")
        .build()
        .unwrap();
    let mut s = Segment::for_spec(&spec);
    s.apply(b"1234", None, Some(i(1)));
    s.apply(b"9", None, Some(i(2)));
    assert_eq!(s.eq(&i(1), 10), vec![b"1234".to_vec()]);
    assert_eq!(s.eq(&i(2), 10), vec![b"9".to_vec()]);
}

#[test]
fn rewriting_a_value_at_another_length_does_not_grow_the_key_dir_forever() {
    let mut s = Segment::new();
    s.set_key_dir(true);
    let str_v = |b: &[u8]| IndexValue::Str(b.to_vec());
    // a caller that does not pass the old value reaches the key dir's
    // in-place rewrite; one that does goes through remove, which compacts
    let mut old = str_v(b"a");
    for n in 0..20_000 {
        old = str_v(if n % 2 == 0 { b"bb" } else { b"a" });
        s.apply(b"row", None, Some(old.clone()));
    }
    let bytes = s.key_dir().map_or(0, |d| d.approx_bytes());
    assert!(bytes < 64 * 1024, "the key dir holds {bytes} bytes for one row");
    assert_eq!(s.key_dir().and_then(|d| d.get(b"row")), Some(old));
}

#[test]
fn a_view_member_losing_its_order_value_can_underflow_and_counts_once() {
    use crate::{MaterializedSet, Membership, SortOrder};
    let mut m = MaterializedSet::new(2, SortOrder::Asc);
    m.apply(b"a", Membership::Member(Some(i(1))));
    m.apply(b"b", Membership::Member(Some(i(2))));
    assert!(m.apply(b"a", Membership::Member(None)), "the set fell below K");
    assert_eq!((m.len(), m.order_excluded()), (1, 1));
    assert!(!m.apply(b"a", Membership::Member(None)), "nothing was removed");
    assert_eq!(m.order_excluded(), 1);
    // a key that was never a member leaving is no underflow
    assert!(!m.apply(b"zz", Membership::NonMember));
    m.apply(b"a", Membership::NonMember);
    assert_eq!(m.order_excluded(), 0);
    m.apply(b"c", Membership::Member(None));
    m.clear();
    assert_eq!(m.order_excluded(), 0);
}

#[test]
fn a_view_line_keeps_a_dash_via_and_a_damaged_one_is_refused() {
    use crate::{Leaf, Tree, ViewCatalog, ViewSpec};
    let t = Tree::Leaf(Leaf::new("a", i(0), i(9)));
    for via in [&b"-"[..], b"--", b"x-"] {
        let v = ViewSpec::new("v", t.clone(), "a").with_via(via.to_vec());
        let back = ViewSpec::from_line(&v.to_line()).expect("round trip");
        assert_eq!(back.via.as_deref(), Some(via), "{:?}", v.to_line());
    }
    // an empty value token and a multi-byte tag are damage, not a panic
    assert!(ViewCatalog::from_sidecar("kevy-view-catalog v1\nv n 0 v 0 - (L n  i1)").is_none());
    assert!(ViewCatalog::from_sidecar("kevy-view-catalog v1\nv n 0 v 0 - (L n é1 i1)").is_none());
}

fn agg_row(g: &[u8], value: IndexValue) -> crate::AggRow {
    crate::AggRow::Member { group: g.to_vec(), value }
}

#[test]
fn an_infinite_value_retracts_cleanly_from_a_sum() {
    use crate::{AggBy, AggSegment};
    let mut s = AggSegment::new();
    s.apply(b"o:3", agg_row(b"g", f(5.0)));
    s.apply(b"o:1", agg_row(b"g", f(f64::INFINITY)));
    assert_eq!(s.group(b"g").sum, f64::INFINITY);
    s.apply(b"o:1", crate::AggRow::Removed);
    assert_eq!(s.group(b"g").sum, 5.0);
    // the same-group fast path, both ways
    s.apply(b"o:3", agg_row(b"g", f(f64::NEG_INFINITY)));
    s.apply(b"o:3", agg_row(b"g", f(1.0)));
    assert_eq!(s.group(b"g").sum, 1.0);
    s.apply(b"o:4", agg_row(b"h", f(f64::INFINITY)));
    s.apply(b"o:5", agg_row(b"h", f(f64::NEG_INFINITY)));
    assert!(s.group(b"h").sum.is_nan());
    assert_eq!(s.top_groups(AggBy::Sum, 2).len(), 2);
}

#[test]
fn top_groups_ranks_exact_integers_as_the_reduce_does() {
    use crate::{AggBy, AggSegment, sort_groups};
    let mut s = AggSegment::new();
    s.apply(b"x", agg_row(b"a", i(9_007_199_254_740_992)));
    s.apply(b"y", agg_row(b"b", i(9_007_199_254_740_993)));
    for (by, first) in [(AggBy::Max, &b"b"[..]), (AggBy::Min, b"a")] {
        let mut all = s.all_groups();
        sort_groups(&mut all, by);
        assert_eq!(all[0].0, first, "reduce {by:?}");
        assert_eq!(s.top_groups(by, 1)[0].0, first, "top {by:?}");
    }
}

#[test]
fn an_excluded_row_is_counted_once_while_it_stays_excluded() {
    use crate::{AggRow, AggSegment};
    let mut s = AggSegment::new();
    for _ in 0..3 {
        s.apply(b"o:1", AggRow::Excluded);
    }
    assert_eq!(s.stats().excluded, 1);
    s.apply(b"o:1", agg_row(b"g", i(1)));
    assert_eq!(s.stats().excluded, 0);
    s.apply(b"o:2", AggRow::Excluded);
    s.apply(b"o:2", AggRow::Removed);
    assert_eq!(s.stats(), s.recompute_stats());
    assert_eq!(s.stats().excluded, 0);
}

#[test]
fn a_split_point_must_be_a_value_of_the_index_type() {
    use crate::{Catalog, CatalogError, IndexKind, IndexSpec, Partitioning, ValType, order_key};
    let spec =
        |ty| IndexSpec::builder("n", "u:", IndexKind::Range, ty).with_field("n").build().unwrap();
    let global = |splits: Vec<Vec<u8>>| Partitioning::Global { splits };
    let refused = Catalog::new().create_with(spec(ValType::I64), global(vec![b"m".to_vec()]));
    assert_eq!(refused, Err(CatalogError::SplitNotOfType));
    // the order encoding of a NaN: sign bit set over NaN's bits
    let nan = (f64::NAN.to_bits() | (1 << 63)).to_be_bytes().to_vec();
    let refused = Catalog::new().create_with(spec(ValType::F64), global(vec![nan.clone()]));
    assert_eq!(refused, Err(CatalogError::SplitNotOfType));
    let mut c = Catalog::new();
    let forty = order_key(ValType::I64, b"40").unwrap();
    c.create_with(spec(ValType::I64), global(vec![forty])).unwrap();
    assert!(!c.set_splits(b"n", vec![b"m".to_vec()]));
    assert!(c.set_splits(b"n", vec![order_key(ValType::I64, b"7").unwrap()]));
    assert!(Catalog::new().create_with(spec(ValType::Str), global(vec![b"m".to_vec()])).is_ok());
}

#[test]
fn a_composite_row_short_of_columns_is_absent() {
    use crate::{CompositeCol, ValType, composite_encode};
    let cols =
        vec![CompositeCol::new("region", ValType::Str), CompositeCol::new("at", ValType::I64)];
    assert_eq!(composite_encode(&cols, &[Some(b"eu")]), None);
    assert!(composite_encode(&cols, &[Some(b"eu"), Some(b"5")]).is_some());
}
