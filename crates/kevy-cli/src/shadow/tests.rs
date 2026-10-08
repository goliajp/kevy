use super::*;

fn bulk(s: &str) -> Reply {
    Reply::Bulk(s.as_bytes().to_vec())
}

/// kevy's paged reply is recognised from its shape, so a caller who
/// never thought about shapes still gets rows rather than nonsense.
#[test]
fn a_paged_reply_is_read_without_being_declared() {
    let reply = Reply::Array(vec![
        bulk("0"),
        Reply::Array(vec![bulk("u:1"), bulk("10"), bulk("u:2"), bulk("20")]),
    ]);
    let rows = rows_of(&reply, Shape::Flat); // deliberately the "wrong" shape
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], (b"u:1".to_vec(), b"10".to_vec()));
}

/// The ambiguity that cannot be detected: member/score pairs look
/// exactly like a plain list. Reading WITHSCORES as flat would make
/// every score a row key and report a divergence on every sample.
#[test]
fn pairs_and_flat_are_told_apart_by_the_caller() {
    let reply = Reply::Array(vec![bulk("u:1"), bulk("10"), bulk("u:2"), bulk("20")]);
    assert_eq!(rows_of(&reply, Shape::Flat).len(), 4, "flat: four rows");
    assert_eq!(rows_of(&reply, Shape::Pairs).len(), 2, "pairs: two rows with scores");
}

/// Lesson 2's consequence: a row the old path has and the new one
/// does not is a writer nobody updated.
#[test]
fn a_row_only_the_old_path_has_is_reported_missing() {
    let old = vec![(b"u:1".to_vec(), vec![]), (b"u:2".to_vec(), vec![])];
    let new = vec![(b"u:1".to_vec(), vec![])];
    let c = compare(&old, &new);
    assert_eq!(c.missing, vec![b"u:2".to_vec()]);
    assert!(c.extra.is_empty());
}

/// Lesson 4's whole point: identical membership, different order.
/// Set comparison alone calls this a match.
#[test]
fn identical_sets_in_different_orders_still_diverge() {
    let old = vec![(b"u:2".to_vec(), b"5".to_vec()), (b"u:1".to_vec(), b"10".to_vec())];
    let new = vec![(b"u:1".to_vec(), b"10".to_vec()), (b"u:2".to_vec(), b"20".to_vec())];
    let c = compare(&old, &new);
    assert!(c.missing.is_empty() && c.extra.is_empty(), "same membership");
    let d = c.first.expect("order must still diverge");
    assert_eq!(d.at, 0);
    // Both sort keys travel with it — that pair is what names the
    // drifting writer.
    assert_eq!(d.old.unwrap().1, b"5".to_vec());
    assert_eq!(d.new.unwrap().1, b"10".to_vec());
}

#[test]
fn agreement_reports_nothing() {
    let rows = vec![(b"u:1".to_vec(), b"10".to_vec())];
    let c = compare(&rows, &rows);
    assert!(c.missing.is_empty() && c.extra.is_empty() && c.first.is_none());
}
