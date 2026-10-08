A connection was closed because its accumulated unparsed input
crossed the query-buffer cap.

Redis exposes the same count as
`client_query_buffer_limit_disconnections`.

Called on the closing decision, not on the close completing, so
a count taken here tells "the server decided and the close has
not landed yet" apart from "the cap was never noticed".

The default does nothing, so an existing implementor gains the
hook without changing:

```
use kevy_rt::{ArgvView, Commands, Route, Store, TxnKind};

#[derive(Clone)]
struct Minimal;
impl Commands for Minimal {
    fn route<A: ArgvView + ?Sized>(&self, _a: &A) -> Route { Route::Local }
    fn dispatch<A: ArgvView + ?Sized>(&self, _s: &mut Store, _a: &A) -> Vec<u8> {
        b"+OK\r\n".to_vec()
    }
    fn is_quit<A: ArgvView + ?Sized>(&self, _a: &A) -> bool { false }
    fn is_write<A: ArgvView + ?Sized>(&self, _a: &A) -> bool { false }
    fn txn_kind<A: ArgvView + ?Sized>(&self, _a: &A) -> TxnKind { TxnKind::Other }
}

// The hook is optional; the default is a no-op.
Minimal.on_query_buffer_exceeded();
```

An implementor that wants the number overrides it and counts;
kevy's own does exactly that, and `INFO stats` reports the total
as `client_query_buffer_limit_disconnections`.
