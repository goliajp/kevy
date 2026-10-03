//! `PUBLISH` from a script.
//!
//! A script runs inside one shard's dispatch, below the runtime's pub/sub
//! fan-out. The call counts the receivers from the shared registries —
//! the count `PUBLISH` replies with — and queues the message; the runtime
//! delivers it as soon as the script returns, before the shard serves
//! anything else. Subscribers see it no earlier than under Redis, whose
//! event loop is held by the script too.

use crate::message::{PubSubPatternReg, PubSubReg};
use kevy_store::glob_match;
use std::cell::RefCell;

thread_local! {
    static REGISTRIES: RefCell<Option<(PubSubReg, PubSubPatternReg)>> = const { RefCell::new(None) };
    static PENDING: RefCell<Vec<(Vec<u8>, Vec<u8>)>> = const { RefCell::new(Vec::new()) };
}

/// Give this shard thread the registries a script's `PUBLISH` counts from.
pub(crate) fn install(channels: PubSubReg, patterns: PubSubPatternReg) {
    REGISTRIES.with(|r| *r.borrow_mut() = Some((channels, patterns)));
}

/// Receivers of `channel`: its subscribers and every pattern subscriber
/// whose pattern matches, with the shards they are on as bits.
pub(crate) fn receivers(
    channels: &PubSubReg,
    patterns: &PubSubPatternReg,
    channel: &[u8],
) -> (u32, u64) {
    let (mut count, mut bits) =
        channels.read().expect("pubsub registry").get(channel).copied().unwrap_or((0, 0));
    let reg = patterns.read().expect("pubsub patterns");
    for (pat, cnt, b) in reg.iter() {
        if glob_match(pat, channel) {
            count = count.saturating_add(*cnt);
            bits |= *b;
        }
    }
    (count, bits)
}

/// `PUBLISH channel message` from a script: the receiver count, with the
/// message queued for delivery when the script returns. A thread no
/// runtime runs on has no subscribers.
///
/// ```
/// assert_eq!(kevy_rt::lua_publish(b"news", b"hello"), 0);
/// ```
pub fn lua_publish(channel: &[u8], message: &[u8]) -> i64 {
    let (count, bits) = REGISTRIES.with(|r| match r.borrow().as_ref() {
        Some((channels, patterns)) => receivers(channels, patterns, channel),
        None => (0, 0),
    });
    if bits != 0 {
        PENDING.with(|p| p.borrow_mut().push((channel.to_vec(), message.to_vec())));
        crate::propagation::arm();
    }
    i64::from(count)
}

/// The messages scripts published during this dispatch.
pub(crate) fn drain() -> Vec<(Vec<u8>, Vec<u8>)> {
    PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()))
}
