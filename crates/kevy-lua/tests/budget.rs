//! The instruction budget is a per-script limit, and the libraries a script sees.

use kevy_lua::Bridge;

const UNDER_BUDGET: &[u8] = b"local s = 0 for i = 1, 30000 do s = s + i end return s";

#[test]
fn every_script_starts_with_the_whole_budget() {
    let mut b = Bridge::with_no_dispatch();
    b.set_instr_budget(200_000);
    for _ in 0..20 {
        assert_eq!(b.eval(UNDER_BUDGET, &[], &[]), b":450015000\r\n");
    }
}

#[test]
fn a_script_after_a_runaway_one_is_still_capped() {
    let mut b = Bridge::with_no_dispatch();
    b.set_instr_budget(200_000);
    assert!(b.eval(b"while true do end", &[], &[]).starts_with(b"-ERR "));
    assert_eq!(b.eval(UNDER_BUDGET, &[], &[]), b":450015000\r\n");
    assert!(b.eval(b"while true do end", &[], &[]).starts_with(b"-ERR "));
}

#[test]
fn a_new_budget_applies_to_the_next_script() {
    let mut b = Bridge::with_no_dispatch();
    assert_eq!(b.eval(UNDER_BUDGET, &[], &[]), b":450015000\r\n");
    b.set_instr_budget(1_000);
    assert!(b.eval(UNDER_BUDGET, &[], &[]).starts_with(b"-ERR "));
    b.set_instr_budget(0);
    assert_eq!(b.eval(UNDER_BUDGET, &[], &[]), b":450015000\r\n");
}

#[test]
fn a_script_sees_the_libraries_redis_gives_it() {
    let mut b = Bridge::with_no_dispatch();
    let src = b"local t = {} for k in pairs(os) do t[#t + 1] = k end
        return {type(coroutine), type(rawget(_G, 'io')), type(rawget(_G, 'package')),
            type(rawget(_G, 'debug')), unpack(t)}";
    assert_eq!(
        b.eval(src, &[], &[]),
        b"*5\r\n$5\r\ntable\r\n$3\r\nnil\r\n$3\r\nnil\r\n$3\r\nnil\r\n$5\r\nclock\r\n"
    );
}
