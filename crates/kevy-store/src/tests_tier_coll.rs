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

fn tiered(name: &str) -> (Store, kevy_tmpdir::TmpDir) {
    let d = kevy_tmpdir::TmpDir::new(name);
    let mut s = Store::new();
    s.enable_tiering(d.path(), 1 << 30).expect("a tier directory");
    (s, d)
}

fn cold(s: &Store, key: &[u8]) -> bool {
    crate::tests_tier::is_cold(s, key)
}

fn filled(name: &str) -> (Store, kevy_tmpdir::TmpDir) {
    let (mut s, d) = tiered(name);
    let m = members(30);
    let refs: Vec<&[u8]> = m.iter().map(Vec::as_slice).collect();
    s.rpush(b"l", &refs).expect("list");
    s.sadd(b"s", &refs).expect("set");
    s.sadd(b"s2", &refs[..10]).expect("set");
    let pairs: Vec<(f64, &[u8])> = refs.iter().enumerate().map(|(i, m)| (i as f64, *m)).collect();
    s.zadd(b"z", &pairs).expect("zset");
    s.arset(b"a", 3, &refs[..5]).expect("array");
    (s, d)
}

#[test]
fn a_read_serves_first_and_brings_back_second_and_a_peek_never() {
    let (mut s, _d) = filled("tier-coll-gate");
    for key in [&b"l"[..], b"s", b"z", b"a"] {
        assert!(s.debug_force_demote(key));
    }
    assert_eq!(
        [s.type_of(b"l"), s.type_of(b"s"), s.type_of(b"z"), s.type_of(b"a")],
        ["list", "set", "zset", "array"]
    );
    // the stub's tag refuses another type's read without a disk read
    let reads = s.tier_stats().preads_total;
    assert_eq!(s.scard(b"l"), Err(crate::StoreError::WrongType));
    assert_eq!(s.llen(b"z"), Err(crate::StoreError::WrongType));
    assert_eq!(s.tier_stats().preads_total, reads);
    // peeks read and leave it cold
    s.peek_scope(|s| {
        assert_eq!(s.llen(b"l"), Ok(30));
        assert_eq!(s.llen(b"l"), Ok(30));
    });
    assert!(cold(&s, b"l"));
    let count = |s: &mut Store, key: &[u8]| -> Result<u64, crate::StoreError> {
        Ok(match key {
            b"l" => s.llen(key)? as u64,
            b"s" => s.scard(key)? as u64,
            b"z" => s.zcard(key)? as u64,
            _ => s.array(key)?.map_or(0, crate::array::ArrayData::count),
        })
    };
    for key in [&b"l"[..], b"s", b"z", b"a"] {
        let read = |s: &mut Store| count(s, key);
        let first = read(&mut s);
        assert!(cold(&s, key), "{key:?}: the first read leaves it cold");
        assert_eq!(read(&mut s), first);
        assert!(!cold(&s, key), "{key:?}: the second read brings it back");
    }
}

#[test]
fn the_multi_key_reads_see_cold_values() {
    let (mut hot, _h) = filled("tier-coll-multi-hot");
    let (mut s, _d) = filled("tier-coll-multi");
    for key in [&b"l"[..], b"s", b"s2", b"z"] {
        assert!(s.debug_force_demote(key));
    }
    let sorted = |mut v: Vec<Vec<u8>>| {
        v.sort();
        v
    };
    assert_eq!(sorted(s.set_snapshot(b"s").unwrap()), sorted(hot.set_snapshot(b"s").unwrap()));
    assert_eq!(s.zset_or_set_members(b"z").unwrap(), hot.zset_or_set_members(b"z").unwrap());
    let members_of = |st: &mut Store, k: &[u8]| {
        let mut v = st.zset_or_set_members(k).unwrap();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    };
    assert_eq!(members_of(&mut s, b"s2"), members_of(&mut hot, b"s2"));
    for key in [&b"l"[..], b"s", b"z"] {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let ta = s.each_element(key, |m| a.push(m.to_vec())).unwrap();
        let tb = hot.each_element(key, |m| b.push(m.to_vec())).unwrap();
        if key == b"s" {
            a.sort();
            b.sort();
        }
        assert_eq!((ta, a), (tb, b));
    }
    assert!(s.debug_force_demote(b"s"));
    assert_eq!(s.sintercard(&[b"s", b"s2"], 0), hot.sintercard(&[b"s", b"s2"], 0));
    assert_eq!(s.each_element(b"a", |_| {}), Err(crate::StoreError::WrongType));
}

#[test]
fn a_snapshot_writes_a_cold_collection_as_its_value() {
    let (mut s, _d) = filled("tier-coll-snapshot");
    type Record = Option<(Vec<u8>, u8)>;
    let before: Vec<(Vec<u8>, Record)> = [&b"l"[..], b"s", b"z", b"a"]
        .iter()
        .map(|k| (k.to_vec(), encode(&value_of(&s, k))))
        .collect();
    for (k, _) in &before {
        assert!(s.debug_force_demote(k));
    }
    for (k, want) in before {
        let stub = value_of(&s, &k);
        assert!(matches!(stub, Value::Cold(_)));
        let back = s.materialize_cold(&k, &stub).expect("a cold value materializes");
        let got = encode(&back);
        if k == b"s" {
            let (g, w) = (got.expect("set"), want.expect("set"));
            assert_eq!((sorted_members(&g.0), g.1), (sorted_members(&w.0), w.1));
        } else {
            assert_eq!(got, want, "{k:?}");
        }
        assert!(cold(&s, &k), "materializing for a snapshot leaves it cold");
    }
}

#[test]
fn a_collection_past_the_weight_cap_stays_hot() {
    let (mut s, _d) = tiered("tier-coll-cap");
    let m = members(20_000);
    let refs: Vec<&[u8]> = m.iter().map(Vec::as_slice).collect();
    s.rpush(b"big", &refs).expect("list");
    s.rpush(b"small", &refs[..100]).expect("list");
    assert!(
        s.estimate_key_bytes(b"big").expect("there") > crate::tier_demote::COLLECTION_SPILL_MAX
    );
    assert!(!s.debug_force_demote(b"big"));
    assert!(s.debug_force_demote(b"small"));
    // a big string is not a collection: the cap is the server's spill cap
    s.set(b"str", vec![b'x'; 1 << 20], None, crate::SetCondition::Always);
    assert!(s.debug_force_demote(b"str"));
}

#[test]
fn a_store_of_collections_fits_a_small_budget() {
    let (mut s, _d) = tiered("tier-coll-budget");
    let m = members(200);
    let refs: Vec<&[u8]> = m.iter().map(Vec::as_slice).collect();
    let pairs: Vec<(f64, &[u8])> = refs.iter().enumerate().map(|(i, m)| (i as f64, *m)).collect();
    for i in 0..400 {
        let k = |t: &str| format!("{t}:{i}").into_bytes();
        s.rpush(&k("l"), &refs).expect("list");
        s.sadd(&k("s"), &refs).expect("set");
        s.zadd(&k("z"), &pairs).expect("zset");
        s.arset(&k("a"), 0, &refs).expect("array");
    }
    let full = s.used_memory();
    let budget = full / 10;
    s.set_tier_budget(budget);
    while s.demote_to_watermark() > 0 {}
    assert!(s.used_memory() <= budget + budget / 20, "{} over {budget}", s.used_memory());
    assert!(s.tier_stats().cold_keys > 1000);
    // every value still answers
    assert_eq!(s.llen(b"l:7"), Ok(200));
    assert_eq!(s.scard(b"s:8"), Ok(200));
    assert_eq!(s.zscore(b"z:9", &m[5]), Ok(Some(5.0)));
    assert_eq!(s.array(b"a:10").expect("array").map(|a| a.count()), Some(200));
}
