This shard's AOF stopped taking writes or fsyncs (`Some`, with the C
library's text for the error, such as `No space left on device`), or takes
them again (`None`). Called once per change, from the shard's thread. Redis
refuses writes with `-MISCONF` while its AOF is in this state; the bytes the
file refused stay queued in order and land once it accepts them.

```
# use kevy_rt::{ArgvView, Commands, Route, Store, TxnKind};
# #[derive(Clone)]
# struct Minimal;
# impl Commands for Minimal {
#     fn route<A: ArgvView + ?Sized>(&self, _a: &A) -> Route { Route::Local }
#     fn dispatch<A: ArgvView + ?Sized>(&self, _s: &mut Store, _a: &A) -> Vec<u8> {
#         b"+OK\r\n".to_vec()
#     }
#     fn is_quit<A: ArgvView + ?Sized>(&self, _a: &A) -> bool { false }
#     fn is_write<A: ArgvView + ?Sized>(&self, _a: &A) -> bool { false }
#     fn txn_kind<A: ArgvView + ?Sized>(&self, _a: &A) -> TxnKind { TxnKind::Other }
# }
// How an implementation turns the fault into Redis's refusal.
let refusal = |fault: Option<&str>| fault.map(|e| format!("-MISCONF Errors writing to the AOF file: {e}\r\n"));
assert_eq!(refusal(None), None);
assert_eq!(
    refusal(Some("No space left on device")).as_deref(),
    Some("-MISCONF Errors writing to the AOF file: No space left on device\r\n"),
);

Minimal.on_aof_fault(None);
```
