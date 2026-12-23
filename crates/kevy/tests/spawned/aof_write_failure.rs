//! A server whose AOF cannot grow, under a file-size limit, answers as Redis
//! does when its disk refuses the AOF: writes and PING get `-MISCONF`, reads
//! still work, and a rewrite that moves the log onto a smaller file lets
//! writes in again. Every reply it acknowledged survives a restart.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const FSIZE_LIMIT: u64 = 128 * 1024;
const MISCONF: &str = "-MISCONF Errors writing to the AOF file: File too large\r\n";

/// A server this test started; killed if the test ends before `stop`.
struct Server(Child);

impl Server {
    fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn spawn(dir: &std::path::Path, port: u16, fsize: Option<u64>, env: &[(&str, &str)]) -> Server {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kevy"));
    cmd.envs(env.iter().copied());
    cmd.args(["--port", &port.to_string(), "--threads", "1", "--dir"])
        .arg(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(limit) = fsize {
        // SAFETY: the closure runs in the forked child before exec and only
        // makes the setrlimit(2) call, which is async-signal-safe.
        unsafe { cmd.pre_exec(move || limit_file_size(limit)) };
    }
    let server = Server(cmd.spawn().expect("spawn kevy"));
    kevy_testnet::assert_listening(port, "kevy");
    server
}

fn limit_file_size(limit: u64) -> std::io::Result<()> {
    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    const RLIMIT_FSIZE: i32 = 1;
    // the hard limit stays open, so the test can lift the soft one later
    const NO_LIMIT: u64 = if cfg!(target_os = "linux") { u64::MAX } else { i64::MAX as u64 };
    let lim = Rlimit { cur: limit, max: NO_LIMIT };
    // SAFETY: `lim` lives on this frame for the call, which only reads it.
    let rc = unsafe { kevy_sys::os::setrlimit(RLIMIT_FSIZE, (&raw const lim).cast()) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

struct Conn(BufReader<TcpStream>);

impl Conn {
    fn open(port: u16) -> Conn {
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Conn(BufReader::new(s))
    }

    fn send(&mut self, args: &[&[u8]]) -> String {
        let mut frame = format!("*{}\r\n", args.len()).into_bytes();
        for a in args {
            frame.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
            frame.extend_from_slice(a);
            frame.extend_from_slice(b"\r\n");
        }
        self.0.get_mut().write_all(&frame).unwrap();
        self.reply()
    }

    fn reply(&mut self) -> String {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        match line.as_bytes()[0] {
            b'$' if line != "$-1\r\n" => {
                let n: usize = line[1..line.len() - 2].parse().unwrap();
                let mut body = vec![0; n + 2];
                self.0.read_exact(&mut body).unwrap();
                line + &String::from_utf8_lossy(&body)
            }
            b'*' => {
                let n: usize = line[1..line.len() - 2].parse().unwrap();
                (0..n).fold(line, |acc, _| acc + &self.reply())
            }
            _ => line,
        }
    }

    fn write_status(&mut self) -> String {
        let info = self.send(&[b"INFO", b"persistence"]);
        info.lines().find_map(|l| l.strip_prefix("aof_last_write_status:")).unwrap().to_owned()
    }
}

fn stop(mut server: Server) {
    // SAFETY: kill(2) on the child this test started and still owns.
    let rc = unsafe { kevy_sys::os::kill(server.id() as i32, 15) };
    assert_eq!(rc, 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            return;
        }
        assert!(Instant::now() < deadline, "the server did not stop on SIGTERM");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_full_aof_refuses_writes_until_a_rewrite_makes_room() {
    let dir = kevy_tmpdir::TmpDir::new("aof-write-failure");
    let port = kevy_testnet::free_port();
    let server = spawn(dir.path(), port, Some(FSIZE_LIMIT), &[]);
    let mut c = Conn::open(port);

    // one key overwritten: the log outgrows the limit, the data does not;
    // the replies do not wait for the file, so the refusal comes some
    // writes after the one that met the limit: some fifty on an idle
    // machine, thousands on a busy one, so the wait is bounded by time
    let mut acked = None;
    let give_up = Instant::now() + Duration::from_secs(30);
    let refused = (0u32..).take_while(|_| Instant::now() < give_up).find_map(|i| {
        let value = format!("{i:04}-{}", "v".repeat(3000));
        let r = c.send(&[b"SET", b"k", value.as_bytes()]);
        if r == "+OK\r\n" {
            acked = Some(value);
            None
        } else {
            Some(r)
        }
    });
    assert_eq!(refused.as_deref(), Some(MISCONF));
    let acked = acked.expect("some write landed before the limit");
    assert_eq!(c.send(&[b"PING"]), MISCONF);
    assert_eq!(c.send(&[b"DEL", b"nokey"]), MISCONF);
    assert_eq!(c.send(&[b"GET", b"k"]), format!("${}\r\n{acked}\r\n", acked.len()));
    assert_eq!(c.send(&[b"ECHO", b"hi"]), "$2\r\nhi\r\n");
    assert_eq!(c.write_status(), "err");
    assert_eq!(c.send(&[b"MULTI"]), "+OK\r\n");
    assert_eq!(c.send(&[b"SET", b"a", b"b"]), MISCONF);
    assert!(c.send(&[b"EXEC"]).starts_with("-EXECABORT"));
    let script = c.send(&[b"EVAL", b"return redis.call('set','a','b')", b"0"]);
    assert!(script.starts_with(MISCONF.trim_end()), "{script}");

    assert!(c.send(&[b"BGREWRITEAOF"]).starts_with('+'));
    let deadline = Instant::now() + Duration::from_secs(10);
    while c.write_status() != "ok" {
        assert!(Instant::now() < deadline, "the rewrite never let writes in again");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(c.send(&[b"SET", b"k", b"after"]), "+OK\r\n");
    assert_eq!(c.send(&[b"INCR", b"n"]), ":1\r\n");
    assert_eq!(c.send(&[b"PING"]), "+PONG\r\n");
    drop(c);
    stop(server);

    let port = kevy_testnet::free_port();
    let server = spawn(dir.path(), port, None, &[]);
    let mut c = Conn::open(port);
    assert_eq!(c.send(&[b"GET", b"k"]), "$5\r\nafter\r\n");
    assert_eq!(c.send(&[b"GET", b"n"]), "$1\r\n1\r\n");
    let info = c.send(&[b"INFO", b"persistence"]);
    assert!(info.contains("aof_last_open_corrupt:0\r\n"), "{info}");
    assert!(info.contains("aof_last_open_dropped_bytes:0\r\n"), "{info}");
    drop(c);
    stop(server);
}

/// Raise the running server's file-size limit, as freeing disk space would.
#[cfg(target_os = "linux")]
fn lift_file_size_limit(pid: u32) {
    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    const RLIMIT_FSIZE: i64 = 1;
    #[cfg(target_arch = "x86_64")]
    const SYS_PRLIMIT64: i64 = 302;
    #[cfg(target_arch = "aarch64")]
    const SYS_PRLIMIT64: i64 = 261;
    let lim = Rlimit { cur: u64::MAX, max: u64::MAX };
    // SAFETY: prlimit64(2) reads `lim` for the call and writes nothing (the
    // old-limit pointer is null); the pid is a child this test started.
    let rc = unsafe {
        kevy_sys::os::syscall(
            SYS_PRLIMIT64,
            i64::from(pid),
            RLIMIT_FSIZE,
            &raw const lim,
            std::ptr::null_mut::<Rlimit>(),
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_aof_takes_the_refused_bytes_once_the_disk_has_room() {
    for uring in ["0", "1"] {
        let dir = kevy_tmpdir::TmpDir::new("aof-write-retry");
        let port = kevy_testnet::free_port();
        let env = [("KEVY_IO_URING", uring)];
        let server = spawn(dir.path(), port, Some(FSIZE_LIMIT), &env);
        let mut c = Conn::open(port);
        let mut acked = 0usize;
        let value = "v".repeat(3000);
        while c.send(&[b"RPUSH", b"l", value.as_bytes()]) != MISCONF {
            acked += 1;
            assert!(acked < 5000, "the limit never refused a write (KEVY_IO_URING={uring})");
        }
        lift_file_size_limit(server.id());
        let deadline = Instant::now() + Duration::from_secs(10);
        while c.write_status() != "ok" {
            assert!(Instant::now() < deadline, "the refused bytes never landed ({uring})");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(c.send(&[b"RPUSH", b"l", b"last"]), format!(":{}\r\n", acked + 1));
        drop(c);
        stop(server);

        let port = kevy_testnet::free_port();
        let server = spawn(dir.path(), port, None, &env);
        let mut c = Conn::open(port);
        assert_eq!(
            c.send(&[b"LLEN", b"l"]),
            format!(":{}\r\n", acked + 1),
            "KEVY_IO_URING={uring}"
        );
        let info = c.send(&[b"INFO", b"persistence"]);
        assert!(info.contains("aof_last_open_corrupt:0\r\n"), "{uring}: {info}");
        drop(c);
        stop(server);
    }
}
