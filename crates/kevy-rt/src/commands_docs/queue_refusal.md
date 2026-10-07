A store gate a command meets before it is queued inside `MULTI`, such as
Redis's refusal of a growing write over `maxmemory`. Asked only when the
command runs on the connection's own shard, with that shard's store; a
command bound for another shard meets the gate there, at `EXEC`. An error
reply marks the transaction dirty as [`Self::queue_error`]'s does, so
`EXEC` answers `-EXECABORT`. The default refuses nothing.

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
let argv = kevy_rt::Argv::from(vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()]);
assert_eq!(Minimal.queue_refusal(&mut Store::new(), &argv), None);
```
