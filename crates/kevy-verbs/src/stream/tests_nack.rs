//! `XNACK` against the replies a Redis 8.10.2 server gave: without `FORCE`
//! an ID the group does not hold pending is left alone; with it, one the
//! stream holds is released, its count starting at 0 or at `RETRYCOUNT`.

use kevy_resp::Argv;
use kevy_store::Store;

fn reply(store: &mut Store, cmd: &str) -> String {
    let a = Argv::from(cmd.split(' ').map(|s| s.as_bytes().to_vec()).collect::<Vec<_>>());
    let mut out = Vec::new();
    let mut buf = [0u8; 32];
    let up = crate::args::upper_verb(&a[0], &mut buf).to_vec();
    crate::exec(store, &up, &a, &mut out);
    String::from_utf8(out).unwrap()
}

#[test]
fn force_releases_what_the_group_does_not_hold() {
    let corpus = [
        ("XADD s 1-0 f v", "$3\r\n1-0\r\n"),
        ("XADD s 2-0 f v", "$3\r\n2-0\r\n"),
        ("XGROUP CREATE s g 0", "+OK\r\n"),
        ("XNACK s g FAIL IDS 1 1-0", ":0\r\n"),
        ("XNACK s g FAIL IDS 2 1-0 9-0 FORCE", ":1\r\n"),
        ("XPENDING s g - + 10", "*1\r\n*4\r\n$3\r\n1-0\r\n$0\r\n\r\n:-1\r\n:0\r\n"),
        ("XNACK s g SILENT IDS 1 2-0 RETRYCOUNT 3 FORCE", ":1\r\n"),
        (
            "XPENDING s g - + 10",
            "*2\r\n*4\r\n$3\r\n1-0\r\n$0\r\n\r\n:-1\r\n:0\r\n*4\r\n$3\r\n2-0\r\n$0\r\n\r\n:-1\r\n:3\r\n",
        ),
    ];
    let mut s = Store::new();
    for (cmd, want) in corpus {
        assert_eq!(reply(&mut s, cmd), want, "{cmd}");
    }
}
