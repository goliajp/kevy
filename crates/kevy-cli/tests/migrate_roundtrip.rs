//! Export → import round-trip against two real servers.

#![allow(clippy::unwrap_used, clippy::panic)]

mod server_bin;

use std::process::{Child, Command};

use kevy_cli::bulk::DeleteMode;
use kevy_cli::migrate::{ImportStart, OnErrorReply, run_export, run_import};
use kevy_resp_client::RespClient;

struct Srv {
    child: Child,
    port: u16,
}

impl Srv {
    fn start() -> Srv {
        // The suite's shared allocator, not an inline bind(:0)-and-close:
        // that pattern lost its race under CI parallelism here too — the
        // one file the 42-copy sweep missed, because its copy lived
        // inline in start() rather than in a fn the sweep could see.
        let port = kevy_testnet::free_port();
        // the kevy server binary lives next to our own test artifacts
        let bin = server_bin::kevy_server();
        assert!(bin.exists(), "kevy server binary still missing at {bin:?}");
        // A data directory of its own: without one the server writes
        // into the test binary's cwd, which is this crate's source
        // directory. Nothing here declares a table today, so nothing
        // lands — but that is a property of the test, not of the setup.
        let dir = std::env::temp_dir().join(format!("kevy-mig-{port}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Keep the server's output. It used to go to /dev/null, and when
        // this test failed with ConnectionRefused under full-workspace
        // parallelism there was nothing to say whether the server had died
        // or simply lost a race — the evidence had been discarded by the
        // test itself.
        let log = dir.join("server.log");
        let out = std::fs::File::create(&log).expect("create server log");
        let err = out.try_clone().expect("dup server log");
        let child = Command::new(&bin)
            .args(["--port", &port.to_string(), "--threads", "2", "--no-aof"])
            .args(["--dir", dir.to_str().unwrap()])
            .stdout(std::process::Stdio::from(out))
            .stderr(std::process::Stdio::from(err))
            .spawn()
            .expect("spawn kevy server");
        // 10 s, not 2: under full-workspace parallelism this test shares the
        // machine with every other build and suite, and a server that needs
        // 3 s to come up is slow, not absent. A wait budget tuned on an idle
        // machine is a flake scheduled for the first busy one.
        kevy_testnet::assert_listening(port, "the server under test");
        Srv { child, port }
    }
    fn client(&self) -> RespClient {
        match RespClient::connect("127.0.0.1", self.port) {
            Ok(c) => c,
            Err(e) => {
                // Say what the server said. A bare ConnectionRefused here is
                // indistinguishable between "it crashed" and "it lost a race
                // with 106 parallel suites", and those want opposite fixes.
                let log =
                    std::env::temp_dir().join(format!("kevy-mig-{}", self.port)).join("server.log");
                let said = std::fs::read_to_string(&log).unwrap_or_default();
                panic!(
                    "connect to 127.0.0.1:{} failed: {e}\n--- server said ---\n{}",
                    self.port,
                    if said.is_empty() { "(nothing)" } else { said.trim() }
                );
            }
        }
    }
}

impl Drop for Srv {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn digest(c: &mut RespClient, prefix: &str) -> String {
    let r = c.request_borrowed(&[b"PREFIX.DIGEST", prefix.as_bytes()]).unwrap();
    format!("{r:?}")
}

#[test]
fn export_import_roundtrip_digest_equal() {
    let src = Srv::start();
    let dst = Srv::start();
    let mut cs = src.client();
    for i in 0..500 {
        cs.request_borrowed(&[b"SET", format!("mig:s:{i}").as_bytes(), format!("v{i}").as_bytes()])
            .unwrap();
        cs.request_borrowed(&[
            b"HSET",
            format!("mig:h:{i}").as_bytes(),
            b"a",
            format!("{i}").as_bytes(),
            b"b",
            b"x",
        ])
        .unwrap();
    }
    cs.request_borrowed(&[b"RPUSH", b"mig:list", b"1", b"2", b"3"]).unwrap();
    cs.request_borrowed(&[b"SADD", b"mig:set", b"p", b"q"]).unwrap();
    cs.request_borrowed(&[b"ZADD", b"mig:zset", b"1.5", b"m", b"2.5", b"n"]).unwrap();
    cs.request_borrowed(&[b"SET", b"mig:ttl", b"soon"]).unwrap();
    cs.request_borrowed(&[b"PEXPIRE", b"mig:ttl", b"60000"]).unwrap();
    cs.request_borrowed(&[b"SET", b"nomig:1", b"skip"]).unwrap();

    let dir = std::env::temp_dir().join(format!("kevy-mig-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("dump.resp");
    let n = run_export(&mut cs, Some(b"mig:"), &file).unwrap().keys;
    assert_eq!(n, 1004, "500+500 rows + list/set/zset/ttl");

    let mut cd = dst.client();
    let rep = run_import(&mut cd, &file, ImportStart::Fresh, OnErrorReply::Abort).unwrap();
    assert_eq!(rep.errors, 0);
    assert!(rep.sent >= 1004, "at least one frame per key: {}", rep.sent);

    let ds = digest(&mut cs, "mig:");
    let dd = digest(&mut cd, "mig:");
    assert_eq!(ds, dd, "src {ds} vs dst {dd}");
    let r = cd.request_borrowed(&[b"EXISTS", b"nomig:1"]).unwrap();
    assert_eq!(format!("{r:?}"), "Int(0)");
    let r = cd.request_borrowed(&[b"PTTL", b"mig:ttl"]).unwrap();
    let s = format!("{r:?}");
    let ms: i64 = s.trim_start_matches("Int(").trim_end_matches(')').parse().unwrap();
    assert!(ms > 30_000 && ms <= 60_000, "absolute TTL carried: {ms}");

    // resume: restart from a zeroed progress file → idempotent, digest equal
    let file2 = dir.join("dump2.resp");
    let n2 = run_export(&mut cs, Some(b"mig:"), &file2).unwrap().keys;
    assert_eq!(n2, n);
    // The documented name is `<src>.progress`, appended — dump2.resp ->
    // dump2.resp.progress. The implementation used with_extension, which
    // REPLACED .resp, and this line matched it bug-for-bug, so the pair
    // passed while both were wrong about the name.
    std::fs::write(progress_of(&file2), b"0").unwrap();
    let rep2 = run_import(&mut cd, &file2, ImportStart::Resume, OnErrorReply::Abort).unwrap();
    assert_eq!(rep2.errors, 0, "idempotent replay");
    assert_eq!(digest(&mut cd, "mig:"), ds);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bulk_ops_and_diff() {
    let srv = Srv::start();
    let mut c = srv.client();
    for i in 0..200 {
        c.request_borrowed(&[b"SET", format!("bk:{i}").as_bytes(), format!("v{i}").as_bytes()])
            .unwrap();
    }
    c.request_borrowed(&[b"SET", b"bk:ttl", b"x"]).unwrap();
    c.request_borrowed(&[b"PEXPIRE", b"bk:ttl", b"60000"]).unwrap();

    // copy-prefix carries values + TTL (COPY REPLACE)
    let copied = kevy_cli::bulk::run_copy_prefix(&mut c, b"bk:", b"ck:", 0).unwrap();
    assert_eq!(copied.keys, 201);
    assert!(copied.skipped.is_empty(), "nothing here is outside the rebuild set");
    let (na, da) = kevy_cli::bulk::run_digest(&mut c, b"bk:").unwrap();
    let (nb, _db) = kevy_cli::bulk::run_digest(&mut c, b"ck:").unwrap();
    assert_eq!((na, nb), (201, 201));
    // digests differ because the KEY participates in the row digest —
    // value equality is checked via a spot key + TTL carry
    let r = c.request_borrowed(&[b"GET", b"ck:42"]).unwrap();
    assert_eq!(format!("{r:?}"), format!("{:?}", kevy_cli::Reply::Bulk(b"v42".to_vec())));
    let r = c.request_borrowed(&[b"PTTL", b"ck:ttl"]).unwrap();
    let ms: i64 =
        format!("{r:?}").trim_start_matches("Int(").trim_end_matches(')').parse().unwrap();
    assert!(ms > 0, "COPY carries TTL: {ms}");
    let _ = da;

    // dry-run counts without deleting
    let n = kevy_cli::bulk::run_delete_prefix(&mut c, b"ck:", 0, DeleteMode::DryRun).unwrap();
    assert_eq!(n, 201);
    let (still, _) = kevy_cli::bulk::run_digest(&mut c, b"ck:").unwrap();
    assert_eq!(still, 201);
    // rate-limited real delete: 201 keys at 400/s ≈ 0.5s (±20% gate lives in onrampgate)
    let t0 = std::time::Instant::now();
    let n = kevy_cli::bulk::run_delete_prefix(&mut c, b"ck:", 400, DeleteMode::Unlink).unwrap();
    let dt = t0.elapsed().as_secs_f64();
    assert_eq!(n, 201);
    assert!(dt > 0.3, "rate limit engaged: {dt:.2}s");
    let (gone, _) = kevy_cli::bulk::run_digest(&mut c, b"ck:").unwrap();
    assert_eq!(gone, 0);

    // diff: same server twice → OK; after a mutation → MISMATCH
    let srv2 = Srv::start();
    let mut c2 = srv2.client();
    let mut c1b = srv.client();
    let mut out = Vec::new();
    let bad = kevy_cli::bulk::run_diff(&mut c1b, &mut c2, &[b"bk:".to_vec()], &mut out).unwrap();
    assert_eq!(bad.len(), 1, "empty dst mismatches: {}", String::from_utf8_lossy(&out));
    // import bk: into srv2 → diff clean
    let dir = std::env::temp_dir().join(format!("kevy-bulk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bk.resp");
    let mut c1c = srv.client();
    kevy_cli::migrate::run_export(&mut c1c, Some(b"bk:"), &file).unwrap();
    kevy_cli::migrate::run_import(&mut c2, &file, ImportStart::Fresh, OnErrorReply::Abort).unwrap();
    let mut out = Vec::new();
    let bad = kevy_cli::bulk::run_diff(&mut c1c, &mut c2, &[b"bk:".to_vec()], &mut out).unwrap();
    assert!(bad.is_empty(), "{}", String::from_utf8_lossy(&out));

    // inspect renders counts
    let mut out = Vec::new();
    kevy_cli::bulk::run_inspect(&mut c1c, b"bk:", &mut out).unwrap();
    let s = String::from_utf8_lossy(&out);
    assert!(s.contains("201 keys") && s.contains("string: 201"), "{s}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every type the engine can hold must leave an export either **in the
/// file** or **in the skipped report**. Neither is optional: a type
/// that is in neither vanishes on migration day while the tool prints
/// a success line.
///
/// Streams are the type that was in neither. The export walked past
/// them, counted them as "vanished between SCAN and read", and said
/// nothing — measured on a 4007-key store that exported 4006.
#[test]
fn every_type_is_either_exported_or_reported() {
    let src = Srv::start();
    let mut cs = src.client();
    // One key per type the server will accept.
    cs.request_borrowed(&[b"SET", b"t:string", b"v"]).unwrap();
    cs.request_borrowed(&[b"RPUSH", b"t:list", b"a"]).unwrap();
    cs.request_borrowed(&[b"SADD", b"t:set", b"m"]).unwrap();
    cs.request_borrowed(&[b"HSET", b"t:hash", b"f", b"v"]).unwrap();
    cs.request_borrowed(&[b"ZADD", b"t:zset", b"1", b"m"]).unwrap();
    cs.request_borrowed(&[b"XADD", b"t:stream", b"*", b"f", b"v"]).unwrap();

    let dir = std::env::temp_dir().join(format!("kevy-types-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("types.resp");
    let out = run_export(&mut cs, Some(b"t:"), &file).unwrap();

    let accounted = out.keys + out.skipped.values().sum::<u64>();
    assert_eq!(
        accounted,
        6,
        "6 keys written, {} exported + {} skipped — the difference is silent loss",
        out.keys,
        out.skipped.values().sum::<u64>()
    );
    assert_eq!(
        out.skipped.get(b"stream".as_slice()).copied(),
        Some(1),
        "the stream must be named in the report, not merely absent: {:?}",
        out.skipped.keys().map(|k| String::from_utf8_lossy(k).into_owned()).collect::<Vec<_>>()
    );

    // copy-prefix reads through the same rebuild set, so it drops the
    // same type and must be as loud about it. It was not: the sibling
    // command kept its silence when export lost its.
    let copied = kevy_cli::bulk::run_copy_prefix(&mut cs, b"t:", b"c:", 0).unwrap();
    assert_eq!(copied.keys + copied.skipped.values().sum::<u64>(), 6);
    assert_eq!(
        copied.skipped.get(b"stream".as_slice()).copied(),
        Some(1),
        "copy-prefix must name what it left behind too"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn progress_of(src: &std::path::Path) -> std::path::PathBuf {
    let mut os = src.as_os_str().to_owned();
    os.push(".progress");
    std::path::PathBuf::from(os)
}

#[test]
fn a_fresh_import_ignores_stale_progress_and_resume_honors_it() {
    // The trap the migration drill found: a completed import leaves
    // progress = EOF on disk. Against a FRESH server, --resume then
    // seeks to the end, imports nothing, and reports success — while a
    // fresh (non-resume) import must start at 0 regardless and reset
    // the file so a crash before its first batch cannot resurrect the
    // stale offset. Both halves pinned here, under the DOCUMENTED
    // progress name (<src>.progress, appended): the old code replaced
    // the extension instead, and the old test matched it bug for bug.
    let srv = Srv::start();
    let mut c = srv.client();
    let dir = std::env::temp_dir().join(format!("kevy-cli-staleprog-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dump = dir.join("dump.kevy");
    std::fs::write(&dump, b"*3\r\n$3\r\nSET\r\n$8\r\nstale:k1\r\n$1\r\nv\r\n").unwrap();
    let eof = dump.metadata().unwrap().len();
    std::fs::write(progress_of(&dump), eof.to_string()).unwrap();

    // resume=true honors the (stale) offset: nothing lands.
    let rep = run_import(&mut c, &dump, ImportStart::Resume, OnErrorReply::Abort).unwrap();
    assert_eq!(rep.sent, 0, "resume from EOF imports nothing");
    let r = c.request_borrowed(&[b"EXISTS", b"stale:k1"]).unwrap();
    assert_eq!(format!("{r:?}"), "Int(0)");

    // resume=false starts at 0 no matter what the file claims…
    let rep = run_import(&mut c, &dump, ImportStart::Fresh, OnErrorReply::Abort).unwrap();
    assert_eq!(rep.sent, 1, "a fresh import starts at zero");
    let r = c.request_borrowed(&[b"EXISTS", b"stale:k1"]).unwrap();
    assert_eq!(format!("{r:?}"), "Int(1)");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A prefix holding glob characters names only the keys that start with
/// it: `a*` must not reach `aX`, and `[x]` must not reach `x`.
#[test]
fn a_glob_character_in_a_prefix_is_matched_literally() {
    let srv = Srv::start();
    let mut c = srv.client();
    for k in [&b"a*1"[..], b"aX1", b"[x]1", b"x1", b"q?1", b"qq1", b"b\\1", b"b1"] {
        c.request(&[b"SET".to_vec(), k.to_vec(), b"v".to_vec()]).unwrap();
    }
    for (prefix, gone) in [(&b"a*"[..], 1), (b"[x]", 1), (b"q?", 1), (b"b\\", 1)] {
        let n = kevy_cli::bulk::run_delete_prefix(&mut c, prefix, 0, DeleteMode::Unlink).unwrap();
        assert_eq!(n, gone, "{}", String::from_utf8_lossy(prefix));
    }
    for k in [&b"aX1"[..], b"x1", b"qq1", b"b1"] {
        let r = c.request(&[b"EXISTS".to_vec(), k.to_vec()]).unwrap();
        assert_eq!(r, kevy_resp::Reply::Int(1), "{} was deleted", String::from_utf8_lossy(k));
    }
}

#[test]
fn copy_prefix_refuses_a_destination_inside_its_source() {
    let srv = Srv::start();
    let mut c = srv.client();
    c.request(&[b"SET".to_vec(), b"a:1".to_vec(), b"v".to_vec()]).unwrap();
    assert!(kevy_cli::bulk::run_copy_prefix(&mut c, b"a:", b"a:b:", 0).is_err());
    assert!(kevy_cli::bulk::run_copy_prefix(&mut c, b"a:", b"z:", 0).is_ok());
}

/// A collection larger than one rebuild command takes, and a hash field
/// with its own TTL, both come through a copy whole.
#[test]
fn a_large_collection_and_a_field_ttl_survive_a_copy() {
    let srv = Srv::start();
    let mut c = srv.client();
    let mut push = vec![b"RPUSH".to_vec(), b"s:list".to_vec()];
    push.extend((0..2500).map(|i| i.to_string().into_bytes()));
    c.request(&push).unwrap();
    let argv = |p: &[&str]| p.iter().map(|w| w.as_bytes().to_vec()).collect::<Vec<_>>();
    c.request(&argv(&["HSET", "s:h", "keep", "1", "brief", "2"])).unwrap();
    c.request(&argv(&["HPEXPIRE", "s:h", "60000", "FIELDS", "1", "brief"])).unwrap();
    kevy_cli::bulk::run_copy_prefix(&mut c, b"s:", b"d:", 0).unwrap();
    assert_eq!(c.request(&argv(&["LLEN", "d:list"])).unwrap(), kevy_resp::Reply::Int(2500));
    let r = c.request(&argv(&["LINDEX", "d:list", "2499"])).unwrap();
    assert_eq!(r, kevy_resp::Reply::Bulk(b"2499".to_vec()));
    let kevy_resp::Reply::Array(ttls) =
        c.request(&argv(&["HPTTL", "d:h", "FIELDS", "2", "keep", "brief"])).unwrap()
    else {
        panic!("HPTTL reply")
    };
    assert_eq!(ttls[0], kevy_resp::Reply::Int(-1), "keep has no TTL");
    assert!(matches!(ttls[1], kevy_resp::Reply::Int(ms) if ms > 0 && ms <= 60_000), "{ttls:?}");
}

/// What `redis-cli --pipe` takes: RESP arrays and inline lines, mixed.
/// Bytes that are neither, or a file that ends inside a command, are an
/// error naming where, never a success that stopped early.
#[test]
fn import_takes_inline_commands_and_refuses_what_it_cannot_read() {
    let srv = Srv::start();
    let mut c = srv.client();
    let dir = kevy_tmpdir::TmpDir::new("import-inline");
    let file = |name: &str, bytes: &[u8]| {
        let p = dir.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    };
    let mixed =
        file("mixed", b"SET a 1\r\n*3\r\n$3\r\nSET\r\n$1\r\nb\r\n$1\r\n2\r\nSET c \"x y\"\n\n");
    let r = run_import(&mut c, &mixed, ImportStart::Fresh, OnErrorReply::Abort).unwrap();
    assert_eq!(r.sent, 3);
    let get = |c: &mut RespClient, k: &[u8]| c.request(&[b"GET".to_vec(), k.to_vec()]).unwrap();
    assert_eq!(get(&mut c, b"c"), kevy_resp::Reply::Bulk(b"x y".to_vec()));
    let junk = file("junk", b"SET d 1\r\n*1\r\n:5\r\n");
    let e = run_import(&mut c, &junk, ImportStart::Fresh, OnErrorReply::Abort).unwrap_err();
    assert!(e.to_string().contains("at byte 9"), "{e}");
    let cut = file("cut", b"SET e 1\r\n*2\r\n$3\r\nGET");
    let e = run_import(&mut c, &cut, ImportStart::Fresh, OnErrorReply::Abort).unwrap_err();
    assert!(e.to_string().contains("ends inside a command"), "{e}");
}
