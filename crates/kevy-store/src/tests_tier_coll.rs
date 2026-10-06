//! Cold collection payloads: every form of every collection type reads
//! back in the form its size gives it and encodes to the same bytes again.

use crate::stream::{AckMode, GroupCreateMode, MissingStream, ReadGroupId, StreamId, XAddIdSpec};
use crate::tier_codec_coll::{decode, encode};
use crate::{Store, Value};

fn value_of(s: &Store, key: &[u8]) -> Value {
    let mut out = None;
    s.snapshot_each(|k, v, _| {
        if k == key {
            out = Some(v.clone());
        }
    });
    out.expect("key present")
}

/// Encode, decode, encode again: same form, and the same bytes (for a
/// set, the same members: a set's order is not part of its value).
fn round_trip(v: &Value) -> Value {
    let (bytes, tag) = encode(v).expect("a collection encodes");
    let back = decode(tag, &bytes).expect("its own payload decodes");
    assert_eq!(core::mem::discriminant(&back), core::mem::discriminant(v), "same form");
    let again = encode(&back).expect("encodes").0;
    if tag == crate::value_cold::COLD_TAG_SET {
        assert_eq!(sorted_members(&again), sorted_members(&bytes), "same members");
    } else {
        assert_eq!(again, bytes, "same bytes");
    }
    back
}

fn sorted_members(payload: &[u8]) -> Vec<&[u8]> {
    let mut at = 4;
    let mut out = Vec::new();
    while at < payload.len() {
        let n = u32::from_le_bytes(payload[at..at + 4].try_into().expect("4 bytes")) as usize;
        out.push(&payload[at + 4..at + 4 + n]);
        at += 4 + n;
    }
    out.sort_unstable();
    out
}

fn members(n: usize) -> Vec<Vec<u8>> {
    (0..n).map(|i| format!("member-{i}-{}", "x".repeat(i % 40)).into_bytes()).collect()
}

#[test]
fn lists_sets_and_zsets_in_every_heap_form() {
    let mut s = Store::new();
    for (key, n) in [(&b"small"[..], 20), (b"big", 16 * 1024 + 7)] {
        let m = members(n);
        let refs: Vec<&[u8]> = m.iter().map(Vec::as_slice).collect();
        s.rpush(&[b"l-", key].concat(), &refs).unwrap();
        s.sadd(&[b"s-", key].concat(), &refs).unwrap();
        let pairs: Vec<(f64, &[u8])> =
            refs.iter().enumerate().map(|(i, m)| ((i % 97) as f64 - 0.5, *m)).collect();
        s.zadd(&[b"z-", key].concat(), &pairs).unwrap();
    }
    let forms = [
        (&b"l-small"[..], "List"),
        (b"l-big", "SegList"),
        (b"s-small", "Set"),
        (b"s-big", "SegSet"),
        (b"z-small", "ZSet"),
        (b"z-big", "SegZSet"),
    ];
    for (key, form) in forms {
        let v = value_of(&s, key);
        assert!(format!("{v:?}").starts_with(form), "{key:?} is a {form}");
        round_trip(&v);
    }
    // the zset comes back ordered by score, ties by member
    let Value::ZSet(z) = round_trip(&value_of(&s, b"z-small")) else { panic!("zset") };
    let order: Vec<(Vec<u8>, f64)> = z.ordered().map(|(m, sc)| (m.to_vec(), sc)).collect();
    let mut sorted = order.clone();
    sorted.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    assert_eq!(order, sorted);
}

#[test]
fn an_array_keeps_its_numbers_strings_and_cursor() {
    let mut s = Store::new();
    let long = vec![b'q'; 40];
    let vals: [&[u8]; 6] = [b"42", b"-7", b"1.5", b"3.0", b"text", &long];
    s.arset(b"a", 5, &vals).unwrap();
    s.arset(b"a", 1 << 40, &[b"far".as_slice()]).unwrap();
    s.arseek(b"a", 99).unwrap();
    let Value::Array(a) = round_trip(&value_of(&s, b"a")) else { panic!("array") };
    let Value::Array(was) = value_of(&s, b"a") else { panic!("array") };
    let got: Vec<_> = a.range(0, crate::ARRAY_MAX_INDEX).collect();
    let want: Vec<_> = was.range(0, crate::ARRAY_MAX_INDEX).collect();
    assert_eq!(got, want);
    assert!(matches!(a.get(5), Some(kevy_bytes::ScalarRef::Int(42))));
    assert!(matches!(a.get(8), Some(kevy_bytes::ScalarRef::Real { dotted: true, .. })));
    assert_eq!((a.cursor(), a.count(), a.weight()), (99, 7, was.weight()));
}

#[test]
fn a_stream_keeps_entries_groups_and_pending() {
    let mut s = Store::new();
    for t in 1..=5u64 {
        let f = vec![(b"f".to_vec(), format!("v{t}").into_bytes()), (b"g".to_vec(), b"w".to_vec())];
        s.xadd(b"st", XAddIdSpec::AutoAll, f, MissingStream::Create, t).unwrap();
    }
    s.xdel(b"st", &[StreamId::new(2, 0)]).unwrap();
    s.xgroup_create(b"st", b"g1", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)
        .unwrap();
    s.xgroup_create(b"st", b"g2", GroupCreateMode::AtId(StreamId::MIN), MissingStream::Refuse)
        .unwrap();
    s.xreadgroup(b"st", b"g1", b"alice", ReadGroupId::New, Some(2), AckMode::Pending, 100).unwrap();
    s.xgroup_create_consumer(b"st", b"g2", b"bob", 150).unwrap();
    let Value::Stream(was) = value_of(&s, b"st") else { panic!("stream") };
    let Value::Stream(back) = round_trip(&value_of(&s, b"st")) else { panic!("stream") };
    assert_eq!(back.export_groups(), was.export_groups());
    let ids = |st: &crate::StreamData| st.entries().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(ids(&back), ids(&was));
    assert_eq!(
        (back.last_id(), back.max_deleted_id(), back.entries_added(), back.length()),
        (was.last_id(), was.max_deleted_id(), was.entries_added(), was.length())
    );
}

#[test]
fn a_short_or_long_payload_is_refused() {
    let mut s = Store::new();
    s.rpush(b"l", &[b"a".as_slice(), b"b"]).unwrap();
    let mut out = None;
    s.snapshot_each(|_, v, _| out = Some(v.clone()));
    let v = out.unwrap();
    let v = match v {
        Value::SmallListInline(l) => {
            Value::List(alloc::sync::Arc::new(crate::small_list::promote(&l)))
        }
        v => v,
    };
    let (bytes, tag) = encode(&v).unwrap();
    assert!(decode(tag, &bytes[..bytes.len() - 1]).is_err());
    assert!(decode(tag, &[bytes.as_slice(), b"x"].concat()).is_err());
    assert!(decode(99, &bytes).is_err());
}
