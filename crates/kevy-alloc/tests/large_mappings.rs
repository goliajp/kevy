//! Direct mappings are counted for the whole process, so this test has a
//! process of its own: any other test mapping a large block meanwhile would
//! move the counts it compares.

use kevy_alloc::{Heap, class};

#[test]
fn large_requests_bypass_the_classes() {
    if !kevy_alloc::os::available() {
        eprintln!("skipped: no anonymous mapping on this target");
        return;
    }
    let mut heap = Heap::new(0);
    let size = class::MAX_SMALL + 1;
    // Direct mappings are counted for the process, not the heap: a large
    // block has no segment and so no owner to route a foreign free to.
    let before = kevy_alloc::large_stats();
    let p = heap.alloc(size, 8).expect("the direct-mapping path serves this");
    let during = kevy_alloc::large_stats();
    assert_eq!(during.large_count, before.large_count + 1);
    assert_eq!(during.live, before.live + size as u64);
    assert!(during.balanced(), "{during:?}");
    // The heap's own snapshot covers the small path only, and balances
    // on its own — as does the large figure, so their sum does too.
    assert!(heap.snapshot().balanced());
    // SAFETY: ours, this size.
    unsafe { heap.dealloc(p, size, 8) };
    let after = kevy_alloc::large_stats();
    assert_eq!(after.large_count, before.large_count);
    assert_eq!(after.live, before.live);
}
