use super::*;
use std::io::BufRead as _;
use std::net::TcpListener;

fn ack(i: usize) -> AckEntry {
    AckEntry {
        key: format!("k{i}").into_bytes(),
        value: format!("v{i}").into_bytes(),
        seq: i as u64,
    }
}

/// A server that answers each GET as it reads it, as kevy does, with
/// `answer` choosing the reply for key number `i`.
fn serve(answer: fn(usize) -> Vec<u8>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut w = s.try_clone().unwrap();
        let mut r = std::io::BufReader::new(s);
        let mut line = Vec::new();
        let mut i = 0;
        // each GET is five lines: *2, $3, GET, $n, key
        while r.read_until(b'\n', &mut line).unwrap() > 0 {
            if line.ends_with(b"\r\n") && line.starts_with(b"k") {
                w.write_all(&answer(i)).unwrap();
                i += 1;
            }
            line.clear();
        }
    });
    port
}

fn bulk(i: usize) -> Vec<u8> {
    format!("$2\r\nv{i}\r\n").into_bytes()
}

#[test]
fn a_log_larger_than_the_socket_buffers_reads_back() {
    let acks: Vec<_> = (0..10).map(ack).collect();
    let port = serve(bulk);
    assert_eq!(verify_all_present(port, &acks), Ok(()));
    // keys and values of 64 KiB each make both the requests and the
    // replies far larger than the socket buffers
    let acks: Vec<_> = (0..200)
        .map(|i| {
            let mut key = format!("k{i}-").into_bytes();
            key.resize(65536, b'k');
            AckEntry { key, value: vec![b'x'; 65536], seq: i }
        })
        .collect();
    let port = serve(|_| {
        let mut r = b"$65536\r\n".to_vec();
        r.extend(std::iter::repeat_n(b'x', 65536));
        r.extend_from_slice(b"\r\n");
        r
    });
    assert_eq!(pipelined_verify_counts(port, &acks), (200, 0, vec![]));
}

#[test]
fn an_error_reply_is_reported_not_counted_lost() {
    let acks: Vec<_> = (0..3).map(ack).collect();
    let port = serve(|i| if i == 1 { b"-LOADING kevy is loading\r\n".to_vec() } else { bulk(i) });
    let (present, lost, corrupted) = pipelined_verify_counts(port, &acks);
    assert_eq!((present, lost), (2, 0));
    assert_eq!(corrupted, [r#"key="k1" replied "-LOADING kevy is loading""#]);
}

#[test]
fn a_stream_cut_short_counts_the_rest_lost() {
    let acks: Vec<_> = (0..3).map(ack).collect();
    let port = serve(|i| if i == 2 { b"$2\r\nv".to_vec() } else { bulk(i) });
    assert_eq!(pipelined_verify_counts(port, &acks), (2, 1, vec![]));
}
