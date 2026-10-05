//! Arrays through both persistence forms: a snapshot record and a
//! rewritten log both give back every item at its index, the insert
//! cursor (2^64-1 included) and the deadline.

use std::time::Duration;

use kevy_store::{ARRAY_MAX_INDEX, Store};

use crate::tests::temp_file;
use crate::{load_snapshot, save_snapshot};

/// One array: every item, the cursor, and whether a deadline is set.
type Image = (Vec<(u64, Vec<u8>)>, u64, bool);

/// [`Image`] per key.
fn image(s: &mut Store, keys: &[&[u8]]) -> Vec<Image> {
    keys.iter()
        .map(|k| {
            let ttl = s.pttl(k) > 0;
            let a = s.array(k).unwrap().expect("an array");
            let mut scratch = Vec::new();
            let items = a
                .range(0, ARRAY_MAX_INDEX)
                .map(|(i, v)| (i, kevy_store::array_text(v, &mut scratch).to_vec()))
                .collect();
            (items, a.cursor(), ttl)
        })
        .collect()
}

const KEYS: &[&[u8]] = &[b"edges", b"big", b"spent", b"timed"];

/// Arrays that cross chunk edges, reach the top index, hold more items
/// than one rewrite frame, and carry each kind of cursor.
fn source() -> Store {
    let mut s = Store::new();
    let pairs: Vec<(u64, &[u8])> = [0, 1, 255, 256, 257, 1 << 40, ARRAY_MAX_INDEX]
        .into_iter()
        .map(|i| (i, b"e".as_slice()))
        .collect();
    s.armset(b"edges", &pairs).unwrap();
    s.arseek(b"edges", 9_223_372_036_854_775_900).unwrap();
    let vals: Vec<Vec<u8>> = (0..300u32).map(|i| format!("v{i}").into_bytes()).collect();
    let refs: Vec<&[u8]> = vals.iter().map(Vec::as_slice).collect();
    s.arset(b"big", 10, &refs).unwrap();
    s.arset(b"spent", 3, &[b"x".as_slice(), b"".as_slice()]).unwrap();
    s.arseek(b"spent", u64::MAX).unwrap();
    s.arset(b"timed", 0, &[b"t".as_slice()]).unwrap();
    s.expire(b"timed", Duration::from_hours(1));
    s.set(b"after", b"still read".to_vec(), None, kevy_store::SetCondition::Always);
    s
}

#[test]
fn a_snapshot_gives_back_items_cursor_and_deadline() {
    let path = temp_file("arrayrt");
    let mut src = source();
    save_snapshot(&src, &path).unwrap();
    let mut dst = Store::new();
    load_snapshot(&mut dst, &path).unwrap();
    assert_eq!(image(&mut dst, KEYS), image(&mut src, KEYS));
    assert_eq!(dst.type_of(b"edges"), "array");
    // the record after the arrays is still in frame
    assert_eq!(dst.get(b"after").unwrap().as_deref(), Some(&b"still read"[..]));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_rewritten_log_gives_back_items_cursor_and_deadline() {
    let mut src = source();
    let (buf, keys) = crate::dump_store_to_buf(&src, crate::AofFormat::V1);
    assert_eq!(keys, 5);
    let text = String::from_utf8_lossy(&buf);
    assert_eq!(text.matches("ARMSET").count(), 5 + 3, "300 items / 64 per frame, one each else");
    assert_eq!(text.matches("ARSEEK").count(), 2, "only cursors away from 0");

    let mut back = Store::new();
    let mut pos = crate::aof::AOF_MAGIC.len();
    let mut argv = kevy_resp::Argv::default();
    while let Ok(Some(used)) = kevy_resp::parse_command_into(&buf[pos..], &mut argv) {
        let args: Vec<Vec<u8>> = argv.iter().map(<[u8]>::to_vec).collect();
        let n = |b: &[u8]| std::str::from_utf8(b).unwrap().parse::<u64>().unwrap();
        match args[0].as_slice() {
            b"ARMSET" => {
                let pairs: Vec<(u64, &[u8])> =
                    args[2..].chunks(2).map(|p| (n(&p[0]), p[1].as_slice())).collect();
                back.armset(&args[1], &pairs).unwrap();
            }
            b"ARSEEK" => assert!(back.arseek(&args[1], n(&args[2])).unwrap()),
            b"PEXPIREAT" => {
                back.expire_at_unix_ms(&args[1], n(&args[2]));
            }
            b"SET" => {
                back.set(&args[1], args[2].clone(), None, kevy_store::SetCondition::Always);
            }
            other => panic!("unexpected verb {:?}", String::from_utf8_lossy(other)),
        }
        pos += used;
    }
    assert_eq!(pos, buf.len(), "every frame parsed");
    assert_eq!(image(&mut back, KEYS), image(&mut src, KEYS));
}
