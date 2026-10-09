//! `maxclients` counts client connections across every shard, and one
//! past it is told so in Redis's words before the close.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::common;

const MAX: usize = 6;

/// The reply to a PING, or nothing when the server already closed the
/// connection (a refused one is closed right after its error).
fn ping(c: &mut std::net::TcpStream) -> Vec<u8> {
    let mut got = vec![0u8; 7];
    match c.write_all(b"*1\r\n$4\r\nPING\r\n").and_then(|()| c.read(&mut got)) {
        Ok(n) => got.truncate(n),
        Err(_) => got.clear(),
    }
    got
}

#[test]
fn the_client_past_maxclients_is_refused_whichever_shard_takes_it() {
    let port = kevy_testnet::free_port();
    let dir = kevy_tmpdir::TmpDir::new("maxclients");
    let stop = Arc::new(AtomicBool::new(false));
    let (stop_t, dir_t) = (stop.clone(), dir.path().to_path_buf());
    let handle = std::thread::spawn(move || {
        let rt = kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(4))
            .bind([127, 0, 0, 1], port)
            .shards(4)
            .with_data_dir(dir_t)
            .with_max_clients(MAX);
        rt.run(stop_t).unwrap();
    });
    kevy_testnet::assert_listening(port, "the server under test");
    // the listening probe's connection may still count until its close is
    // seen, so a refused place is dropped and taken again
    let connect = || {
        let c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        c
    };
    let mut held = Vec::new();
    common::until("every place taken", || {
        held.retain_mut(|c| ping(c) == b"+PONG\r\n");
        while held.len() < MAX {
            held.push(connect());
        }
        held.iter_mut().all(|c| ping(c) == b"+PONG\r\n")
    });
    let mut extra = connect();
    let mut reply = Vec::new();
    extra.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"-ERR max number of clients reached\r\n");
    drop(held.pop());
    common::until("the closed client's place", || ping(&mut connect()) == b"+PONG\r\n");
    stop.store(true, Ordering::SeqCst);
    drop(std::net::TcpStream::connect(("127.0.0.1", port)));
    handle.join().unwrap();
}
