use super::*;

/// A 4-shard even split mirroring the server's contiguous slot ranges,
/// encoded as a `CLUSTER SLOTS` reply, then parsed + routed.
fn four_shard_reply() -> Reply {
    // 16384 / 4 = 4096 slots each.
    let row = |start: i64, end: i64, port: i64| {
        Reply::Array(vec![
            Reply::Int(start),
            Reply::Int(end),
            Reply::Array(vec![
                Reply::Bulk(b"127.0.0.1".to_vec()),
                Reply::Int(port),
                Reply::Bulk(b"nodeid".to_vec()),
                Reply::Array(vec![]),
            ]),
        ])
    };
    Reply::Array(vec![
        row(0, 4095, 7001),
        row(4096, 8191, 7002),
        row(8192, 12287, 7003),
        row(12288, 16383, 7004),
    ])
}

#[test]
fn parse_and_build_4_shard_topology() {
    let ranges = parse_cluster_slots(four_shard_reply()).unwrap();
    assert_eq!(ranges.len(), 4);
    let (nodes, slot_to_shard) = build_topology(&ranges).unwrap();
    assert_eq!(nodes.len(), 4);
    assert_eq!(nodes[0], ("127.0.0.1".to_string(), 7001));
    assert_eq!(nodes[3], ("127.0.0.1".to_string(), 7004));
    // Every slot maps to the advertised shard.
    assert_eq!(slot_to_shard[0], 0);
    assert_eq!(slot_to_shard[4095], 0);
    assert_eq!(slot_to_shard[4096], 1);
    assert_eq!(slot_to_shard[8192], 2);
    assert_eq!(slot_to_shard[16383], 3);
}

#[test]
fn keys_route_to_their_slot_owner() {
    let ranges = parse_cluster_slots(four_shard_reply()).unwrap();
    let (_, slot_to_shard) = build_topology(&ranges).unwrap();
    // A key's shard = its CRC16 slot's owner — the same mapping the server
    // enforces, so `-MOVED` never fires.
    for k in ["k0", "k1", "user:42", "rate:10.0.0.1", "gl:abc"] {
        let slot = key_hash_slot(k.as_bytes()) as usize;
        let shard = slot_to_shard[slot] as usize;
        // Sanity: slot's owner is the contiguous-range shard.
        assert_eq!(shard, slot / 4096, "key {k} slot {slot}");
    }
}

#[test]
fn rejects_empty_and_malformed() {
    assert!(parse_cluster_slots(Reply::Int(1)).is_err());
    assert!(build_topology(&[]).is_err());
    assert!(parse_cluster_slots(Reply::Array(vec![Reply::Array(vec![Reply::Int(0)])])).is_err());
}

#[test]
fn a_slot_past_the_last_one_is_a_malformed_reply() {
    let row = |start: i64, end: i64| {
        Reply::Array(vec![
            Reply::Int(start),
            Reply::Int(end),
            Reply::Array(vec![Reply::Bulk(b"127.0.0.1".to_vec()), Reply::Int(7001)]),
        ])
    };
    for (start, end) in [(16000, 16384), (16384, 16384), (100, 99)] {
        assert!(parse_cluster_slots(Reply::Array(vec![row(start, end)])).is_err(), "{start}-{end}");
    }
    assert!(parse_cluster_slots(Reply::Array(vec![row(0, 16383)])).is_ok());
}
