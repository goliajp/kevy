//! An in-memory rewrite image refuses a source that yields a cold stub
//! instead of its value, rather than leaving the value out.

use super::*;

struct Stubbed;

impl SnapshotSource for Stubbed {
    fn for_each_entry(&self, mut f: impl FnMut(&[u8], &kevy_store::Value, Option<u64>)) {
        f(b"warm", &kevy_store::Value::Str(kevy_store::SmallBytes::from_slice(b"v")), None);
        let stub = kevy_store::ColdRef::from_seg_parts(1, 64);
        f(b"cold", &kevy_store::Value::Cold(stub), None);
    }
}

#[test]
fn an_image_with_a_cold_stub_is_refused() {
    let err = try_dump_store_to_buf(&Stubbed, AofFormat::V2).expect_err("the stub is refused");
    assert!(err.to_string().contains("cold stub"), "{err}");
}

#[test]
#[should_panic(expected = "every value could be rendered")]
fn the_infallible_form_panics_on_a_cold_stub() {
    let _ = dump_store_to_buf(&Stubbed, AofFormat::V2);
}
