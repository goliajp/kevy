//! The internal record verbs: written by kevy to its own records (the
//! AOF, the replication stream, snapshots), applied on replay and on a
//! replica, refused from a client. None is a Redis command.

/// The internal record verb that carries a stream consumer's last contact
/// with its group: `XINTERNAL.CONSUMERSEEN key group consumer unix-ms`.
/// kevy writes it to the AOF, the replication stream and the feed, and
/// applies it on replay and on a replica; a client that sends it is
/// refused. It is not a Redis command and is not documented as one.
///
/// ```
/// use kevy_resp::ops_table::{CONSUMER_SEEN, spec, surface};
/// let row = spec(CONSUMER_SEEN).unwrap();
/// assert!(row.write && row.surfaces == surface::REPLAY | surface::REWRITE, "applied and rewritten, never served");
/// ```
pub const CONSUMER_SEEN: &str = "XINTERNAL.CONSUMERSEEN";

/// The internal record verb that carries the whole index, view and table
/// catalog: `XINTERNAL.CATALOG lineage version index view table`. Every
/// catalog command is recorded as one, and every snapshot and rewritten
/// log keeps the current one; replay and a replica apply it when it is
/// newer than what they hold. A client that sends it is refused.
///
/// ```
/// use kevy_resp::ops_table::{CATALOG, spec, surface};
/// let row = spec(CATALOG).unwrap();
/// assert!(row.write && row.surfaces == surface::REPLAY, "applied, never served");
/// ```
pub const CATALOG: &str = "XINTERNAL.CATALOG";

/// The internal record verb that dates the writes after it:
/// `XINTERNAL.CLOCK unix-ms`. kevy writes one to the AOF and the
/// replication stream ahead of a write whenever the second has moved since
/// the last, while it keeps write stamps for table rows; replay and a
/// replica stamp the rows written after it with that time. A client that
/// sends it is refused.
///
/// ```
/// use kevy_resp::ops_table::{CLOCK, spec, surface};
/// let row = spec(CLOCK).unwrap();
/// assert!(row.write && row.surfaces == surface::REPLAY, "applied, never served");
/// ```
pub const CLOCK: &str = "XINTERNAL.CLOCK";

/// The internal record verb that carries row write stamps:
/// `XINTERNAL.STAMPS key secs [key secs …]`. A rewritten log ends with
/// these, so the rows it rebuilds keep the time they were last written;
/// replay sets them. A client that sends it is refused.
///
/// ```
/// use kevy_resp::ops_table::{STAMPS, spec, surface};
/// let row = spec(STAMPS).unwrap();
/// assert!(row.write && row.surfaces == surface::REPLAY | surface::REWRITE, "applied and rewritten, never served");
/// ```
pub const STAMPS: &str = "XINTERNAL.STAMPS";

/// The internal record verb that puts back a pending entry of a stream
/// consumer group, the entry it names still in the stream or not:
/// `XINTERNAL.PENDING key group consumer delivery-ms delivery-count id`.
/// A rewritten log writes one for each pending entry whose stream entry
/// is gone, which no client command can make again. A client that sends
/// it is refused.
///
/// ```
/// use kevy_resp::ops_table::{PENDING, spec, surface};
/// let row = spec(PENDING).unwrap();
/// assert!(row.write && row.surfaces == surface::REPLAY | surface::REWRITE, "applied and rewritten, never served");
/// ```
pub const PENDING: &str = "XINTERNAL.PENDING";
