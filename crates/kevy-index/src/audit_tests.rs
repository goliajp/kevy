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
