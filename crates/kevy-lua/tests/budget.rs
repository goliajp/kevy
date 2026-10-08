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

#[test]
fn pcall_and_xpcall_do_not_catch_a_spent_budget() {
    let mut b = Bridge::with_no_dispatch();
    b.set_instr_budget(200_000);
    for src in [
        &b"pcall(function() while true do end end) while true do end"[..],
        b"for i = 1, 3 do pcall(function() while true do end end) end return 1",
        b"local ok = pcall(function() while true do end end) return 1",
        b"xpcall(function() while true do end end, function(e) while true do end end) return 1",
        b"xpcall(function() while true do end end, function(e) return e end) while true do end",
        b"pcall(pcall, function() while true do end end) return 1",
    ] {
        let reply = b.eval(src, &[], &[]);
        assert!(
            reply.starts_with(b"-ERR ")
                && reply.windows(27).any(|w| w == b"instruction budget exceeded"),
            "{}: {}",
            String::from_utf8_lossy(src),
            String::from_utf8_lossy(&reply)
        );
    }
    // an ordinary error is still caught, and the next script runs normally
    assert_eq!(b.eval(b"local ok = pcall(error, 'x') return ok and 1 or 0", &[], &[]), b":0\r\n");
    assert_eq!(
        b.eval(b"return select('#', xpcall(error, function(e) return e end))", &[], &[]),
        b":2\r\n"
    );
    assert_eq!(b.eval(UNDER_BUDGET, &[], &[]), b":450015000\r\n");
}
