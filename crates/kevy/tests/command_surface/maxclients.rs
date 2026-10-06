//! `maxclients` counts client connections across every shard, and one
//! past it is told so in Redis's words before the close.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::common;

const MAX: usize = 6;

fn ping(c: &mut std::net::TcpStream) -> Vec<u8> {
    c.write_all(b"*1\r\n$4\r\nPING\r\n").unwrap();
    let mut got = vec![0u8; 7];
    let n = c.read(&mut got).unwrap();
    got.truncate(n);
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
    // the listening probe's connection may still count; wait for its close
    let connect = || {
        let c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        c
    };
    let mut held = Vec::new();
    common::until("every place but one taken", || {
        held.retain_mut(|c| ping(c) == b"+PONG\r\n");
        while held.len() < MAX - 1 {
            held.push(connect());
        }
        held.iter_mut().all(|c| ping(c) == b"+PONG\r\n")
    });
    let mut last = connect();
    assert_eq!(ping(&mut last), b"+PONG\r\n");
    held.push(last);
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
