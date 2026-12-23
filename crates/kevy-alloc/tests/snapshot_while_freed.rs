//! Reading a heap's statistics while other threads free its memory.
//!
//! The freeing threads post what they give back in two sums, and the owner
//! reads the two one after the other. A batch posted in between used to
//! make the owner subtract more than it had, which panics where overflow
//! is checked and reports about 2^64 bytes of rounding where it is not.

#![allow(clippy::unwrap_used)]

use std::ptr::NonNull;
use std::sync::mpsc;
use std::thread;

use kevy_alloc::Heap;

const FREERS: usize = 2;
const ALLOCATIONS: usize = 60_000;

/// One owner allocates blocks of `size` and reads its statistics as it
/// goes; two other threads free every block.
fn read_while_freed(size: usize) {
    if !kevy_alloc::os::available() {
        eprintln!("skipped: no anonymous mapping on this target");
        return;
    }
    let mut owner = Heap::new(1);
    thread::scope(|s| {
        let mut to_freers = Vec::new();
        for f in 0..FREERS {
            let (tx, rx) = mpsc::channel::<usize>();
            to_freers.push(tx);
            s.spawn(move || {
                let mut heap = Heap::new(2 + f);
                while let Ok(addr) = rx.recv() {
                    let p = NonNull::new(addr as *mut u8).unwrap();
                    // SAFETY: the owner allocated it with this size and
                    // alignment and sent it here only.
                    unsafe { heap.dealloc(p, size, 8) };
                }
                heap.reclaim();
            });
        }
        for i in 0..ALLOCATIONS {
            let p = owner.alloc(size, 8).unwrap();
            to_freers[i % FREERS].send(p.as_ptr() as usize).unwrap();
            if i % 5 == 0 {
                owner.drain_foreign();
                let st = owner.snapshot();
                assert!(st.balanced(), "{st:?}");
                assert!(st.live <= st.mapped && st.rounding <= st.mapped, "{st:?}");
                assert!(st.cache <= st.mapped, "{st:?}");
            }
        }
        drop(to_freers);
    });
    owner.drain_foreign();
    let st = owner.snapshot();
    assert!(st.balanced(), "{st:?}");
    assert_eq!((st.live, st.rounding, st.cache), (0, 0, 0), "{st:?}");
}

/// Exactly a slot, so there is no rounding to absorb a wrong figure.
#[test]
fn blocks_of_a_whole_slot() {
    read_while_freed(32_768);
}

#[test]
fn blocks_smaller_than_their_slot() {
    read_while_freed(20_000);
}

#[test]
fn small_blocks() {
    read_while_freed(64);
}
