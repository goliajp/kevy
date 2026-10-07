```
# use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
# let port = kevy_testnet::free_port();
# let dir = std::env::temp_dir().join(format!("kevy-client-doc-{}-{port}", std::process::id()));
# std::fs::create_dir_all(&dir)?;
# let stop = Arc::new(AtomicBool::new(false));
# let server = std::thread::spawn({
#     let (stop, dir) = (stop.clone(), dir.clone());
#     move || {
#         kevy_rt::Runtime::builder(kevy::KevyCommands::sharded(1))
#             .bind([127, 0, 0, 1], port)
#             .shards(1)
#             .with_data_dir(dir)
#             .run(stop)
#     }
# });
# kevy_testnet::assert_listening(port, "kevy");
use kevy_client::Connection;

// the same business code, whichever backend the URL names
fn visit(conn: &mut Connection) -> kevy_client::KevyResult<i64> {
    conn.incr(b"visits")
}
for url in ["mem://".to_string(), format!("kevy://127.0.0.1:{port}")] {
    let mut conn = Connection::connect(&url)?;
    assert_eq!(visit(&mut conn)?, 1);
    assert_eq!(visit(&mut conn)?, 2);
}
# stop.store(true, Ordering::SeqCst);
# let _ = std::net::TcpStream::connect(("127.0.0.1", port));
# server.join().unwrap()?;
# std::fs::remove_dir_all(&dir)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

# Errors

Every command method returns a [`KevyResult`]. The **read errors**: on a
server, [`KevyError::Io`] when the connection fails or closes before the
whole reply arrives, or the reply is not valid RESP, and
[`KevyError::Protocol`] carrying the server's error text (such as
`WRONGTYPE ...`) or naming a reply of a kind the command does not answer
with; on an embedded store, the error of the matching
[`kevy_embedded::Store`] call, as [`KevyError::Store`] for a refusal such as
[`StoreError::WrongType`]. The **write errors** are the read errors plus, on
an embedded store, [`KevyError::Closed`] after it has shut down,
[`KevyError::ReadOnly`] on a replica, and [`KevyError::Io`] when its
persistence log cannot be written. A wrong-type error is
`KevyError::Protocol` with the server's `WRONGTYPE` text on a server and
`KevyError::Store(StoreError::WrongType)` on an embedded store. A command
only a server can run returns [`KevyError::Unsupported`] on an embedded
store.
