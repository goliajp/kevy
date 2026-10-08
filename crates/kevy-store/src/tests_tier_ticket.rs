//! Cold records read with the lock released: a staged read is the one the
//! next access uses, and a key changed between the ticket and the stage is
//! served as it is now, never from the stale bytes.
#![allow(clippy::unwrap_used, clippy::panic)]

use crate::Store;
use crate::tests_tier::is_cold;

fn tiered(name: &str) -> (Store, kevy_tmpdir::TmpDir) {
    let d = kevy_tmpdir::TmpDir::new(name);
    let mut s = Store::new();
    s.enable_tiering(d.path(), 1 << 30).unwrap();
    (s, d)
}

fn set(s: &mut Store, k: &[u8], v: &[u8]) {
    s.set(k, v.to_vec(), None, crate::SetCondition::Always);
}

#[test]
fn a_staged_read_is_the_read_the_access_makes() {
    let (mut s, _d) = tiered("ticket-staged");
    let v = vec![b'v'; 4000];
    set(&mut s, b"k", &v);
    assert!(s.debug_force_demote(b"k") && is_cold(&s, b"k"));
    let before = s.tier_stats().preads_total;
    let read = s.cold_ticket(b"k").expect("cold").read().unwrap();
    s.stage_cold(read);
    assert_eq!(s.get(b"k").unwrap().unwrap().as_ref(), v.as_slice());
    assert!(s.tier_staged.is_empty(), "the stage was taken");
    assert_eq!(s.tier_stats().preads_total, before + 1, "the staged read counts once");
    assert!(s.cold_ticket(b"hot-or-absent").is_none());
}

#[test]
fn a_key_changed_after_its_ticket_is_served_as_it_is_now() {
    let (mut s, _d) = tiered("ticket-stale");
    set(&mut s, b"k", &[b'a'; 4000]);
    assert!(s.debug_force_demote(b"k"));
    let stale = s.cold_ticket(b"k").unwrap().read().unwrap();
    // meanwhile the key is overwritten and goes cold again
    set(&mut s, b"k", &[b'b'; 4000]);
    assert!(s.debug_force_demote(b"k"));
    s.stage_cold(stale);
    assert_eq!(s.get(b"k").unwrap().unwrap().as_ref(), &[b'b'; 4000][..]);
    // and a stage for another key is not served for this one
    set(&mut s, b"j", &[b'c'; 4000]);
    assert!(s.debug_force_demote(b"j"));
    let for_j = s.cold_ticket(b"j").unwrap().read().unwrap();
    s.stage_cold(for_j);
    assert_eq!(s.get(b"k").unwrap().unwrap().as_ref(), &[b'b'; 4000][..]);
}

#[test]
fn a_segment_backed_row_reads_through_its_ticket() {
    let d = kevy_tmpdir::TmpDir::new("ticket-seg");
    let mut s = Store::new();
    s.enable_seg_rows(d.path()).unwrap();
    s.hset(b"user:1", &[(b"name".as_slice(), b"ada".as_slice())]).unwrap();
    let sealed = s.seal_rows_to_seg(b"user", &[b"user:1".to_vec()]).unwrap().expect("sealed");
    assert_eq!(s.commit_row_eviction(&sealed), 1);
    let read = s.cold_ticket(b"user:1").expect("a seg-backed stub").read().unwrap();
    s.stage_cold(read);
    assert_eq!(s.hget(b"user:1", b"name").unwrap(), Some(&b"ada"[..]));
    assert!(s.tier_staged.is_empty(), "the stage was taken");
}

#[test]
fn a_planned_read_finishes_as_a_direct_read_does() {
    use std::os::unix::fs::FileExt;
    let (mut s, _d) = tiered("ticket-plan");
    let v = vec![b'p'; 5000];
    set(&mut s, b"k", &v);
    assert!(s.debug_force_demote(b"k"));
    let ticket = s.cold_ticket(b"k").unwrap();
    let plan = ticket.plan().expect("a vlog record is one read");
    // read the planned bytes the way a ring would, through the fd
    let file = std::fs::File::open(format!("/dev/fd/{}", plan.fd)).unwrap();
    let mut image = vec![0u8; plan.len];
    file.read_exact_at(&mut image, plan.offset).unwrap();
    assert!(!s.staged_for(b"k"));
    s.stage_cold(ticket.finish(image).unwrap());
    assert!(s.staged_for(b"k"));
    assert_eq!(s.get(b"k").unwrap().unwrap().as_ref(), v.as_slice());
}
