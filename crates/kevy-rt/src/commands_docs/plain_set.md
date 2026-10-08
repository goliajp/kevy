Whether a `SET key value` on this shard would do nothing in the command
layer but write the value: no gate that could refuse it, no memory bound,
nothing derived from the keyspace to update. The io_uring reactor then
receives a large value straight into the buffer the store keeps, instead
of copying it through the command path. The default is `false`: a
command layer that has not said so gets every SET through
[`Self::dispatch`].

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
assert!(!Minimal.plain_set(&Store::new(), b"k"));
```
