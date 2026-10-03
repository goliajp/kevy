//! The settings a host gives a [`Bridge`]: the hooks behind `os.clock`,
//! `redis.log`, `redis.set_repl` and `redis.acl_check_cmd`, the version
//! scripts see, and the instruction budget.

use crate::Bridge;

impl Bridge {
    /// Set the clock behind `os.clock`, in seconds. Redis answers with
    /// the CPU time the process has used, which only the host can read;
    /// the default is the time since the process first ran a script.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// b.set_os_clock(|| 2.5);
    /// assert_eq!(b.eval(b"return tostring(os.clock())", &[], &[]), b"$3\r\n2.5\r\n");
    /// ```
    pub fn set_os_clock(&mut self, clock: fn() -> f64) {
        self.hooks.clock = clock;
    }

    /// Where `redis.log(level, ...)` writes: the level (0 debug, 1 verbose,
    /// 2 notice, 3 warning) and the message. By default nowhere.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// b.set_log(|level, msg| assert_eq!((level, msg), (3, &b"disk 90% full"[..])));
    /// assert_eq!(b.eval(b"redis.log(redis.LOG_WARNING, 'disk', '90%', 'full')", &[], &[]), b"$-1\r\n");
    /// ```
    pub fn set_log(&mut self, log: fn(u8, &[u8])) {
        self.hooks.log = log;
    }

    /// What `redis.set_repl(flags)` tells the host: where the script's next
    /// writes are recorded (bit 1 the AOF, bit 2 the replicas). By default
    /// nothing.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// b.set_repl_hook(|flags| assert_eq!(flags, 1));
    /// assert_eq!(b.eval(b"redis.set_repl(redis.REPL_AOF)", &[], &[]), b"$-1\r\n");
    /// ```
    pub fn set_repl_hook(&mut self, repl: fn(u8)) {
        self.hooks.repl = repl;
    }

    /// How `redis.acl_check_cmd(...)` checks a command line: `Err` is the
    /// error it raises. By default every command passes.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// b.set_command_check(|argv| if argv[0] == b"GET" { Ok(()) } else { Err("Invalid command") });
    /// assert_eq!(b.eval(b"return redis.acl_check_cmd('GET', 'k')", &[], &[]), b":1\r\n");
    /// assert!(b.eval(b"return redis.acl_check_cmd('NOPE')", &[], &[]).starts_with(b"-ERR Invalid command"));
    /// ```
    pub fn set_command_check(&mut self, check: fn(&[&[u8]]) -> Result<(), &'static str>) {
        self.hooks.check = check;
    }

    /// The version `redis.REDIS_VERSION` and `redis.REDIS_VERSION_NUM`
    /// report, `major.minor.patch`; for VMs built after the call.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// b.set_redis_version("7.4.0");
    /// assert_eq!(b.eval(b"return redis.REDIS_VERSION_NUM", &[], &[]), b":459776\r\n");
    /// ```
    pub fn set_redis_version(&mut self, version: &'static str) {
        self.version = version;
    }

    /// Write scripts' results in RESP3, for a client that has switched to
    /// it with `HELLO 3`; RESP2 by default. Set before each call that runs
    /// a script for a client.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// b.set_resp3_replies(true);
    /// assert_eq!(b.eval(b"return {double = 1.5}", &[], &[]), b",1.5\r\n");
    /// b.set_resp3_replies(false);
    /// assert_eq!(b.eval(b"return {double = 1.5}", &[], &[]), b"$3\r\n1.5\r\n");
    /// ```
    pub fn set_resp3_replies(&mut self, on: bool) {
        self.resp3_replies = on;
    }

    /// Override the per-Vm instruction budget (~5 s ≈ 200 M instr by
    /// default). `0` disables the cap (unlimited execution).
    ///
    /// Setting it does NOT affect already-spawned VMs in the pool —
    /// you can pair the call with [`Bridge::script_flush`] to force
    /// a respawn under the new budget, or leave existing VMs as-is
    /// and only catch new dialects.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// b.set_instr_budget(10_000);
    /// // a runaway script is stopped and reported, not left spinning
    /// assert!(b.eval(b"while true do end", &[], &[]).starts_with(b"-"));
    /// ```
    pub fn set_instr_budget(&mut self, n: i64) {
        self.instr_budget = n;
    }
}
