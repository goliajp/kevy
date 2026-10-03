//! The settings a host passes through to its [`LuaHost`]'s bridge.

use crate::LuaHost;

impl<T: 'static> LuaHost<T> {
    /// Forward [`kevy_lua::Bridge::set_instr_budget`] — set the
    /// per-Vm instruction cap. The operator wires `[lua]
    /// time_limit_ms` here at server startup.
    ///
    /// ```
    /// let mut host = kevy_lua_host::LuaHost::<()>::new(|_, _argv, _ro| Vec::new());
    /// host.set_instr_budget(1_000);
    /// assert!(host.eval(&mut (), b"while true do end", &[], &[]).starts_with(b"-"));
    /// ```
    pub fn set_instr_budget(&mut self, n: i64) {
        self.bridge.set_instr_budget(n);
    }

    /// Forward [`kevy_lua::Bridge::set_os_clock`].
    ///
    /// ```
    /// let mut host = kevy_lua_host::LuaHost::<()>::new(|_, _argv, _ro| Vec::new());
    /// host.set_os_clock(|| 1.0);
    /// assert_eq!(host.eval(&mut (), b"return os.clock()", &[], &[]), b":1\r\n");
    /// ```
    pub fn set_os_clock(&mut self, clock: fn() -> f64) {
        self.bridge.set_os_clock(clock);
    }

    /// Forward [`kevy_lua::Bridge::set_log`].
    ///
    /// ```
    /// let mut host = kevy_lua_host::LuaHost::<()>::new(|_, _argv, _ro| Vec::new());
    /// host.set_log(|_level, _msg| {});
    /// ```
    pub fn set_log(&mut self, log: fn(u8, &[u8])) {
        self.bridge.set_log(log);
    }

    /// Forward [`kevy_lua::Bridge::set_repl_hook`].
    ///
    /// ```
    /// let mut host = kevy_lua_host::LuaHost::<()>::new(|_, _argv, _ro| Vec::new());
    /// host.set_repl_hook(|_flags| {});
    /// ```
    pub fn set_repl_hook(&mut self, repl: fn(u8)) {
        self.bridge.set_repl_hook(repl);
    }

    /// Forward [`kevy_lua::Bridge::set_command_check`].
    ///
    /// ```
    /// let mut host = kevy_lua_host::LuaHost::<()>::new(|_, _argv, _ro| Vec::new());
    /// host.set_command_check(|_argv| Ok(()));
    /// ```
    pub fn set_command_check(&mut self, check: fn(&[&[u8]]) -> Result<(), &'static str>) {
        self.bridge.set_command_check(check);
    }

    /// Forward [`kevy_lua::Bridge::set_resp3_replies`].
    ///
    /// ```
    /// let mut host = kevy_lua_host::LuaHost::<()>::new(|_, _argv, _ro| Vec::new());
    /// host.set_resp3_replies(true);
    /// ```
    pub fn set_resp3_replies(&mut self, on: bool) {
        self.bridge.set_resp3_replies(on);
    }

    /// Forward [`kevy_lua::Bridge::set_redis_version`].
    ///
    /// ```
    /// let mut host = kevy_lua_host::LuaHost::<()>::new(|_, _argv, _ro| Vec::new());
    /// host.set_redis_version("7.4.0");
    /// ```
    pub fn set_redis_version(&mut self, version: &'static str) {
        self.bridge.set_redis_version(version);
    }

    /// Forward [`kevy_lua::Bridge::set_allowed_dialects`].
    ///
    /// ```
    /// use kevy_lua::LuaVersion;
    /// let mut host = kevy_lua_host::LuaHost::<()>::new(|_, _argv, _ro| Vec::new());
    /// host.set_allowed_dialects(&[LuaVersion::Lua51, LuaVersion::Lua54]);
    /// assert_eq!(host.eval(&mut (), b"#!lua version=5.4\nreturn 3 // 2", &[], &[]), b":1\r\n");
    /// assert!(host.eval(&mut (), b"#!lua version=5.3\nreturn 1", &[], &[]).starts_with(b"-ERR"));
    /// ```
    pub fn set_allowed_dialects(&mut self, versions: &[kevy_lua::LuaVersion]) {
        self.bridge.set_allowed_dialects(versions);
    }
}
