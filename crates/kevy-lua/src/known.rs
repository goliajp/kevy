//! The bridge for a caller that keeps the script cache itself, as the
//! server does across its shards: run a script by digest, compile it
//! ahead of running, and drop what the caller no longer caches.

use crate::pool::{dialect_slot, version_tag};
use crate::{
    Bridge, Reply, ScriptSha1, dispatch, errfmt, host, marshal, pool, resp, sha1, shebang,
};
use luna_core::runtime::value::Value;

impl Bridge {
    /// [`Bridge::eval`] for a caller that keeps the script cache itself
    /// and already has the digest: nothing is added to this bridge's
    /// cache, and `script` is compiled only the first time `sha1` runs on
    /// its dialect. `sha1` must be the digest of `script`.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// let sha = kevy_lua::sha1::sha1(b"return 2");
    /// assert_eq!(b.eval_known(sha, b"return 2", &[], &[]), b":2\r\n");
    /// assert_eq!(b.script_exists(&[sha]), [false]);
    /// ```
    pub fn eval_known(
        &mut self,
        sha1: ScriptSha1,
        script: &[u8],
        keys: &[&[u8]],
        args: &[&[u8]],
    ) -> Reply {
        let run = dispatch::Run {
            f: std::rc::Rc::clone(&self.dispatch),
            read_only: self.read_only.get(),
            hooks: self.hooks,
            resp3: std::cell::Cell::new(false),
            budgeted: self.instr_budget > 0,
        };
        let resp3 = self.resp3_replies;
        let budget = (self.instr_budget > 0).then_some(self.instr_budget);
        let (slot, f) = match self.prepare(&sha1, script) {
            Ok(t) => t,
            Err(reply) => return reply,
        };
        // the VM's budget counts down across calls and clears when it runs
        // out, so every script starts with a fresh one
        slot.vm.set_instr_budget(budget);
        host::bind_keys_argv(&mut slot.vm, keys, args);
        let (result, setresp3) = dispatch::with_run(run, || slot.vm.call_value(f, &[]));
        match result {
            Ok(results) => {
                let first = results.first().copied().unwrap_or(Value::Nil);
                marshal::value(&mut slot.vm, first, resp3, setresp3)
            }
            Err(e) => errfmt::raised(&mut slot.vm, &e, &sha1::hex(&sha1), slot.fmt),
        }
    }

    /// Read-only counterpart of [`Bridge::eval_known`], as
    /// [`Bridge::eval_ro`] is of [`Bridge::eval`].
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::new(|_argv: &[&[u8]], ro: bool| {
    ///     if ro { b":1\r\n".to_vec() } else { b":0\r\n".to_vec() }
    /// });
    /// let src = b"return redis.call('PING')";
    /// assert_eq!(b.eval_known_ro(kevy_lua::sha1::sha1(src), src, &[], &[]), b":1\r\n");
    /// ```
    pub fn eval_known_ro(
        &mut self,
        sha1: ScriptSha1,
        script: &[u8],
        keys: &[&[u8]],
        args: &[&[u8]],
    ) -> Reply {
        self.read_only.set(true);
        let r = self.eval_known(sha1, script, keys, args);
        self.read_only.set(false);
        r
    }

    /// Compile `script` (whose digest is `sha1`) without running it, as
    /// Redis does before it caches a script: `Err` is the reply for a
    /// shebang or syntax error. The function stays compiled for the next
    /// [`Bridge::eval_known`] of `sha1`.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// assert!(b.compile(kevy_lua::sha1::sha1(b"return 1"), b"return 1").is_ok());
    /// let bad = b.compile(kevy_lua::sha1::sha1(b"return +"), b"return +").unwrap_err();
    /// assert!(bad.starts_with(b"-ERR Error compiling script (new function): user_script:1:"));
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the error reply when the `#!` line is one Redis would refuse,
    /// when the dialect it names is switched off by `allow_dialects`, or when
    /// the script does not compile.
    pub fn compile(&mut self, sha1: ScriptSha1, script: &[u8]) -> Result<(), Reply> {
        self.prepare(&sha1, script).map(|_| ())
    }

    fn prepare(
        &mut self,
        sha1: &ScriptSha1,
        script: &[u8],
    ) -> Result<(&mut pool::VmSlot, Value), Reply> {
        let (sh, body) = shebang::parse(script).map_err(|msg| errfmt::err_line(&msg))?;
        if !self.allow[dialect_slot(sh.version)] {
            let msg =
                format!("dialect {} disabled by [lua] allow_dialects", version_tag(sh.version));
            return Err(resp::err(msg.as_bytes()));
        }
        let slot = self.vm_for(sh.version);
        let f = slot.function(sha1, body, script.starts_with(b"#!"))?;
        Ok((slot, f))
    }

    /// Keep only the compiled scripts `keep` accepts, for a caller whose
    /// own cache dropped the rest.
    ///
    /// ```
    /// let mut b = kevy_lua::Bridge::with_no_dispatch();
    /// let sha = kevy_lua::sha1::sha1(b"return 4");
    /// b.compile(sha, b"return 4").ok();
    /// b.retain(|_| false);
    /// assert_eq!(b.eval_known(sha, b"return 4", &[], &[]), b":4\r\n");
    /// ```
    pub fn retain(&mut self, mut keep: impl FnMut(&ScriptSha1) -> bool) {
        for slot in self.vms.iter_mut().flatten() {
            slot.retain(&mut keep);
        }
    }
}
