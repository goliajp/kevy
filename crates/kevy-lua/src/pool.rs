//! The per-dialect VM pool behind [`Bridge`]: which slot a dialect
//! lives in, how a sandbox VM is built on first use, and how the
//! bridge reports itself.

use crate::{Bridge, Reply, ScriptSha1, cjson, cmsgpack, dispatch, errfmt};
use luna_core::numeric::FloatFmt;
use luna_core::runtime::value::Value;
use luna_core::version::LuaVersion;
use luna_core::vm::exec::Vm;
use luna_core::vm::host_roots::HostRootTicket;
use std::collections::HashMap;

/// Redis's `pcall`: an error object caught with a string or number `err`
/// field comes back as that field, the way pcall reported errors before
/// error objects existed. Neither `pcall` nor `xpcall` catches a spent
/// instruction budget: once it is spent they raise again, and an
/// `xpcall` handler is not run.
const PCALL: &str = r##"
local raw, rawx, type, select, error, rawset = pcall, xpcall, type, select, error, rawset
local spent = __kevy_budget_spent
rawset(_G, "__kevy_budget_spent", nil)
local function rethrow(ok, ...)
  if not ok and spent() then error((...), 0) end
  return ok, ...
end
xpcall = function(f, ...)
  if select("#", ...) == 0 then error("bad argument #2 to 'xpcall' (value expected)", 2) end
  local h = ...
  if type(h) ~= "function" then return rethrow(rawx(f, ...)) end
  return rethrow(rawx(f, function(e)
    if spent() then return e end
    return h(e)
  end, select(2, ...)))
end
local function settle(ok, ...)
  if ok then return true, ... end
  local e = ...
  if spent() then error(e, 0) end
  if type(e) == "table" then
    local m = e.err
    local t = type(m)
    if t == "string" or t == "number" then return false, m end
  end
  return false, e
end
pcall = function(...)
  if select("#", ...) == 0 then error("bad argument #1 to 'pcall' (value expected)", 2) end
  return settle(raw(...))
end
"##;

/// One dialect's VM and the scripts compiled on it, by digest. A compiled
/// function is pinned as a host root so the collector keeps it.
pub(crate) struct VmSlot {
    pub(crate) vm: Vm,
    compiled: HashMap<ScriptSha1, HostRootTicket>,
    pub(crate) fmt: FloatFmt,
}

impl VmSlot {
    /// The compiled function for `sha`, compiling `body` on first use. A
    /// script that had a shebang line compiles with that line left blank,
    /// so its line numbers count the shebang as line 1.
    pub(crate) fn function(
        &mut self,
        sha: &ScriptSha1,
        body: &[u8],
        shebang: bool,
    ) -> Result<Value, Reply> {
        if let Some(f) = self.compiled.get(sha).and_then(|t| self.vm.read_host(*t)) {
            return Ok(f);
        }
        let loaded = if shebang {
            let mut src = Vec::with_capacity(body.len() + 1);
            src.push(b'\n');
            src.extend_from_slice(body);
            self.vm.load(&src, errfmt::CHUNK)
        } else {
            self.vm.load(body, errfmt::CHUNK)
        };
        let f = Value::Closure(loaded.map_err(|e| errfmt::compile_error(&e))?);
        let ticket = self.vm.pin_host(f);
        self.compiled.insert(*sha, ticket);
        Ok(f)
    }

    /// Release the compiled functions `keep` refuses.
    pub(crate) fn retain(&mut self, keep: &mut impl FnMut(&ScriptSha1) -> bool) {
        let vm = &mut self.vm;
        self.compiled.retain(|sha, t| {
            let kept = keep(sha);
            if !kept {
                let _ = vm.unpin(*t);
            }
            kept
        });
    }
}

/// The globals Redis gives a script beyond the libraries: none of base
/// Lua's that reach outside the script (`print`, `getfenv`, `setfenv`,
/// `newproxy`), an `os` table with only `clock`, Redis's `pcall`, and a
/// metatable on `_G` refusing a new global or a read of a missing one.
fn install_globals(vm: &mut Vm) {
    for name in ["print", "getfenv", "setfenv", "newproxy"] {
        let _ = vm.set_global(name, Value::Nil);
    }
    let clock = vm.native(dispatch::os_clock);
    let os = vm.table_of([("clock", clock)]);
    let _ = vm.set_global("os", Value::Table(os));
    crate::bit::install(vm);
    crate::structlib::install(vm);
    let spent = vm.native(dispatch::budget_spent);
    let _ = vm.set_global("__kevy_budget_spent", spent);
    let _ = vm.eval_chunk(PCALL, "=kevy");
    let _ = vm.eval_chunk(GLOBALS, "=kevy");
}

/// Redis's guard on `_G`. Raised at level 2, the errors name the script's
/// line, as Redis's do.
const GLOBALS: &str = r##"
local error, tostring, setmetatable = error, tostring, setmetatable
setmetatable(_G, {
  __index = function(_, k)
    error("Script attempted to access nonexistent global variable '" .. tostring(k) .. "'", 2)
  end,
  __newindex = function()
    error("Attempt to modify a readonly table", 2)
  end,
  __metatable = false,
})
"##;

fn float_fmt(v: LuaVersion) -> FloatFmt {
    match v {
        LuaVersion::Lua51 | LuaVersion::Lua52 => FloatFmt::Legacy14,
        LuaVersion::Lua53 | LuaVersion::Lua54 | LuaVersion::MacroLua => FloatFmt::G14,
        LuaVersion::Lua55 => FloatFmt::TwoStage55,
    }
}

pub(crate) fn dialect_slot(v: LuaVersion) -> usize {
    match v {
        LuaVersion::Lua51 => 0,
        LuaVersion::Lua52 => 1,
        LuaVersion::Lua53 => 2,
        LuaVersion::Lua54 => 3,
        LuaVersion::MacroLua => 4,
        LuaVersion::Lua55 => 5,
    }
}

impl Bridge {
    /// Number of dialect VMs currently spawned. Test-only helper —
    /// production code doesn't need to inspect the pool.
    #[cfg(test)]
    fn vm_count(&self) -> usize {
        self.vms.iter().filter(|s| s.is_some()).count()
    }

    /// Lazily build the sandbox Vm for `version`. Conservative
    /// default: base + math + string + table + coroutine libraries,
    /// no JIT, no bytecode loading; each script gets the instruction
    /// budget when it starts (see [`Bridge::eval_known`]). The `redis`
    /// host table is installed once at Vm-construction time; KEYS /
    /// ARGV are re-bound per `eval` call (see [`Bridge::eval`]).
    pub(crate) fn vm_for(&mut self, version: LuaVersion) -> &mut VmSlot {
        let slot = &mut self.vms[dialect_slot(version)];
        if slot.is_none() {
            let mut vm = Vm::sandbox(version)
                .open_base()
                .open_math()
                .open_string()
                .open_table()
                .open_coroutine()
                .build();
            crate::redislib::install(&mut vm, self.version);
            // BullMQ + Sidekiq Pro require the `cmsgpack` global.
            cmsgpack::install_cmsgpack(&mut vm);
            cjson::install_cjson(&mut vm);
            install_globals(&mut vm);
            *slot = Some(VmSlot { vm, compiled: HashMap::new(), fmt: float_fmt(version) });
        }
        slot.as_mut().expect("just-inserted Vm")
    }
}

pub(crate) fn version_tag(v: LuaVersion) -> &'static str {
    match v {
        LuaVersion::Lua51 => "5.1",
        LuaVersion::Lua52 => "5.2",
        LuaVersion::Lua53 => "5.3",
        LuaVersion::Lua54 => "5.4",
        LuaVersion::MacroLua => "macro",
        LuaVersion::Lua55 => "5.5",
    }
}

impl core::fmt::Debug for Bridge {
    /// Reports the bridge's configuration and how much of it is live,
    /// without touching the VMs or the dispatch closure.
    ///
    /// Neither can be printed: luna-core's `Vm` has no `Debug`, and
    /// `dispatch` is an `Rc<dyn Fn>` with no identity worth showing. The
    /// VMs are reported as a count of spawned slots, which is the thing
    /// worth knowing about them from outside — whether a dialect has been
    /// used yet.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Bridge")
            .field("vms_spawned", &self.vms.iter().filter(|v| v.is_some()).count())
            .field("read_only", &self.read_only.get())
            .field("instr_budget", &self.instr_budget)
            .field("allow", &self.allow)
            .field("cached_scripts", &self.script_cache.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use crate::{Bridge, FlushMode};

    #[test]
    fn eval_reuses_vm_across_calls() {
        let mut b = Bridge::with_no_dispatch();
        assert_eq!(b.eval(b"return 1", &[], &[]), b":1\r\n");
        assert_eq!(b.eval(b"return 2", &[], &[]), b":2\r\n");
        // One VM should be cached for the 5.1 default dialect.
        assert_eq!(b.vm_count(), 1);
    }

    #[test]
    fn script_flush_drops_vm_pool() {
        let mut b = Bridge::with_no_dispatch();
        let _ = b.eval(b"return 1", &[], &[]);
        assert_eq!(b.vm_count(), 1);
        b.script_flush(FlushMode::Sync);
        assert_eq!(b.vm_count(), 0);
    }
}
