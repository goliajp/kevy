use super::*;

#[test]
fn an_encrypted_client_refuses_a_redirect_it_has_no_key_for() {
    // a node that accepts and never answers: the refusal must come
    // before any request is sent anywhere
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("kevy://{}", l.local_addr().unwrap());
    let mut c = ReadWriteClient::connect_urls(&url, &[&url]).unwrap();
    assert!(!c.encrypted, "plain URLs are not encrypted");
    assert_eq!(c.replica_count(), 1);
    c.encrypted = true;
    // nothing listens at port 1: following the redirect would fail
    // with ConnectionRefused, not PermissionDenied
    let e = c.request_via_writer("127.0.0.1:1", &[b"SET".to_vec()]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert!(e.to_string().contains("no key"), "{e}");
    drop(l);
}

/// The client sends to the primary exactly what the server counts as a
/// write, plus the commands that write no key but only the primary can
/// answer for: checked over every verb the server documents.
#[test]
fn routes_to_the_primary_what_the_server_counts_as_a_write() {
    use kevy_rt::Commands;
    const PRIMARY_ONLY: &[&str] = &[
        "BGREWRITEAOF",
        "BGSAVE",
        "CONFIG",
        "DISCARD",
        "EXEC",
        "MULTI",
        "PUBLISH",
        "REPLICAOF",
        "SAVE",
        "SLAVEOF",
        "UNWATCH",
        "WATCH",
    ];
    let server = kevy::KevyCommands::new();
    let mut differ = Vec::new();
    for m in kevy::verb_meta::VERB_META {
        let server_write = server.is_write(&kevy::Argv::from(vec![m.name.as_bytes().to_vec()]));
        let want = server_write || PRIMARY_ONLY.contains(&m.name);
        if is_write_verb(m.name.as_bytes()) != want {
            differ.push(format!("{} (server write: {server_write})", m.name));
        }
    }
    assert!(kevy::verb_meta::VERB_META.len() > 150, "the server's verb table did not load");
    assert!(differ.is_empty(), "the client routes these unlike the server: {differ:#?}");
}

#[test]
fn writes_classified_correctly() {
    for verb in [&b"SET"[..], b"DEL", b"LPUSH", b"HSET", b"ZADD", b"XADD", b"FLUSHDB", b"REPLICAOF"]
    {
        assert!(is_write_verb(verb), "{:?} should be write", std::str::from_utf8(verb));
    }
}

#[test]
fn reads_classified_correctly() {
    for verb in
        [&b"GET"[..], b"HGET", b"LRANGE", b"SMEMBERS", b"ZSCORE", b"XRANGE", b"PING", b"INFO"]
    {
        assert!(!is_write_verb(verb), "{:?} should be read", std::str::from_utf8(verb));
    }
}

#[test]
fn classification_is_case_insensitive() {
    assert!(is_write_verb(b"set"));
    assert!(is_write_verb(b"Set"));
    assert!(is_write_verb(b"SET"));
    assert!(!is_write_verb(b"get"));
    assert!(!is_write_verb(b"Get"));
}

#[test]
fn long_verb_doesnt_panic_on_classification() {
    // Verbs longer than 32 bytes (silly but legal RESP) are
    // truncated by the upper-buf — they fall through to the
    // catch-all read classification.
    assert!(!is_write_verb(&[b'X'; 64]));
}

// ---- scope MISDIRECTED parser ----

#[test]
fn parse_misdirected_basic() {
    let r = Reply::Error(b"MISDIRECTED writer is 10.0.0.1:6004".to_vec());
    assert_eq!(parse_misdirected(&r).as_deref(), Some("10.0.0.1:6004"));
}

#[test]
fn parse_misdirected_strips_trailing_crlf() {
    // Some encoders leave `\r\n` in the Error payload; parser
    // tolerates both shapes.
    let r = Reply::Error(b"MISDIRECTED writer is 10.0.0.1:6004\r\n".to_vec());
    assert_eq!(parse_misdirected(&r).as_deref(), Some("10.0.0.1:6004"));
}

#[test]
fn parse_misdirected_rejects_unrelated_error() {
    let r = Reply::Error(b"ERR something else".to_vec());
    assert!(parse_misdirected(&r).is_none());
    // Non-Error replies are also rejected.
    let r = Reply::Simple(b"OK".to_vec());
    assert!(parse_misdirected(&r).is_none());
}

#[test]
fn split_host_port_dotted_v4_and_dns() {
    assert_eq!(split_host_port("10.0.0.1:6004"), Some(("10.0.0.1", 6004)));
    assert_eq!(split_host_port("db.local:6105"), Some(("db.local", 6105)));
}

#[test]
fn parse_quiesced_basic() {
    let r = Reply::Error(b"QUIESCED migrating to 10.0.0.1:6004".to_vec());
    assert_eq!(parse_quiesced(&r).as_deref(), Some("10.0.0.1:6004"));
}

#[test]
fn parse_quiesced_strips_trailing_crlf() {
    let r = Reply::Error(b"QUIESCED migrating to 10.0.0.1:6004\r\n".to_vec());
    assert_eq!(parse_quiesced(&r).as_deref(), Some("10.0.0.1:6004"));
}

#[test]
fn parse_quiesced_rejects_unrelated_error() {
    let r = Reply::Error(b"MISDIRECTED writer is 10.0.0.1:6004".to_vec());
    assert!(parse_quiesced(&r).is_none());
    let r = Reply::Simple(b"OK".to_vec());
    assert!(parse_quiesced(&r).is_none());
}

#[test]
fn split_host_port_rejects_bad_inputs() {
    assert!(split_host_port("nohost:").is_none());
    assert!(split_host_port(":6004").is_none());
    assert!(split_host_port("no-colon").is_none());
    assert!(split_host_port("host:99999").is_none()); // u16 overflow
}

/// A node that answers its one connection's requests from `replies`, in
/// order, and records what it was sent.
fn scripted(replies: Vec<Vec<u8>>) -> (u16, std::sync::mpsc::Receiver<Vec<Vec<u8>>>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
        for reply in replies {
            let (argv, used) = loop {
                if let Some(done) = kevy_resp::parse_command(&buf).unwrap() {
                    break done;
                }
                let n = s.read(&mut chunk).unwrap();
                assert!(n > 0, "client hung up");
                buf.extend_from_slice(&chunk[..n]);
            };
            buf.drain(..used);
            let _ = tx.send(argv.iter().map(<[u8]>::to_vec).collect());
            s.write_all(&reply).unwrap();
        }
    });
    (port, rx)
}

#[test]
fn a_cached_writer_that_moved_on_is_forgotten() {
    let (w1, _) =
        scripted(vec![b"+OK\r\n".to_vec(), b"-MISDIRECTED writer is 127.0.0.1:1\r\n".to_vec()]);
    let to_w1 = format!("-MISDIRECTED writer is 127.0.0.1:{w1}\r\n").into_bytes();
    let (primary, sent) = scripted(vec![to_w1, b"+OK\r\n".to_vec()]);
    let mut c = ReadWriteClient::connect(("127.0.0.1", primary), &[]).unwrap();
    let set = [b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()];
    assert_eq!(c.request_write(&set).unwrap(), Reply::Simple(b"OK".to_vec()));
    // w1 has since let the scope go: the client asks the primary again
    assert_eq!(c.request_write(&set).unwrap(), Reply::Simple(b"OK".to_vec()));
    assert_eq!(sent.iter().take(2).count(), 2, "both writes reached the primary");
    assert!(c.scope_key_targets.is_empty());
}

#[test]
fn a_subcommand_verb_is_not_cached_under_its_second_word() {
    assert_eq!(routing::cache_key(&[b"SET".to_vec(), b"k".to_vec()]), Some(&b"k"[..]));
    let xgroup = [b"XGROUP".to_vec(), b"CREATE".to_vec(), b"s".to_vec()];
    assert_eq!(routing::cache_key(&xgroup), None);
}

#[test]
fn a_transaction_stays_on_the_primary() {
    // the replica would answer GET directly; inside MULTI the primary queues it
    let (replica, replica_sent) = scripted(vec![]);
    let (primary, _) = scripted(vec![
        b"+OK\r\n".to_vec(),
        b"+QUEUED\r\n".to_vec(),
        b"*1\r\n$1\r\nv\r\n".to_vec(),
        b"$1\r\nv\r\n".to_vec(),
    ]);
    let mut c =
        ReadWriteClient::connect(("127.0.0.1", primary), &[("127.0.0.1", replica)]).unwrap();
    let argv = |p: &[&str]| p.iter().map(|w| w.as_bytes().to_vec()).collect::<Vec<_>>();
    assert_eq!(c.request(&argv(&["MULTI"])).unwrap(), Reply::Simple(b"OK".to_vec()));
    assert_eq!(c.request(&argv(&["GET", "k"])).unwrap(), Reply::Simple(b"QUEUED".to_vec()));
    assert!(matches!(c.request(&argv(&["EXEC"])).unwrap(), Reply::Array(_)));
    assert!(!c.pinned, "EXEC ends it");
    assert!(replica_sent.try_recv().is_err(), "the replica saw nothing");
}
