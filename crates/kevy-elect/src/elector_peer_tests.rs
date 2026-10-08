//! Only the elector's peers count: a stranger's heartbeat lends no
//! quorum and its ACCEPT is no vote, and a vote is the sender's own.

use std::time::Instant;

use crate::{Elector, Message, Role};

fn three(node: &str, role: Role) -> Elector {
    Elector::new(node, vec!["a".into(), "b".into(), "c".into()], "a:6004", role)
}

#[test]
fn a_heartbeat_from_a_stranger_lends_no_quorum() {
    let mut a = three("a", Role::Primary);
    let t0 = Instant::now();
    for stranger in ["x", "y", "a"] {
        let hb =
            Message::Hb { epoch: 1, node_id: stranger.into(), role: Role::Replica, repl_offset: 0 };
        a.on_message(stranger, hb, t0);
    }
    assert!(!a.has_quorum(t0), "strangers and itself made a minority look like a majority");
    let hb = Message::Hb { epoch: 1, node_id: "b".into(), role: Role::Replica, repl_offset: 0 };
    a.on_message("b", hb, t0);
    assert!(a.has_quorum(t0));
}

#[test]
fn a_vote_counts_for_its_sender_and_only_a_peers() {
    let mut a = three("a", Role::Candidate);
    a.role = Role::Candidate;
    a.epoch = 5;
    a.on_message("x", Message::Accept { epoch: 5, accepter_id: "b".into() }, Instant::now());
    a.on_message("a", Message::Accept { epoch: 5, accepter_id: "c".into() }, Instant::now());
    assert!(a.accept_votes.is_empty(), "{:?}", a.accept_votes);
    a.on_message("b", Message::Accept { epoch: 5, accepter_id: "c".into() }, Instant::now());
    assert_eq!(a.accept_votes.iter().collect::<Vec<_>>(), [&"b".to_string()]);
}
