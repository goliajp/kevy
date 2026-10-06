//! The value log's compression accounting, split from `info.rs` for the
//! file-length rule.

/// The value log's compression accounting, summed across shards; field
/// names mirror the last four lines of the server's `INFO # Tiering`.
/// Payload plus frame headers against raw bytes is the ratio; the
/// dictionaries are memory, one per vlog file.
/// # Examples
///
/// ```
/// use kevy_embedded::{Config, Store};
/// // untiered: the section does not exist, so neither do its terms
/// let s = Store::open(Config::default()).unwrap();
/// assert!(s.tier_compression().is_none());
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct KevyTierCompression {
    /// Value bytes before encoding, over the vlog files on disk.
    ///
    /// ```
    /// # use kevy_embedded::{Config, Store};
    /// # let dir = kevy_tmpdir::TmpDir::new("tier-info-doc");
    /// # let s = Store::open(Config::default().with_persist(dir.path()).with_tier_budget(1 << 20))?;
    /// # s.set(b"cold", &[b'x'; 4096])?;
    /// # assert!(s.debug_force_demote(b"cold"));
    /// assert_eq!(s.tier_compression().unwrap().vlog_raw_bytes, 4096);
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    pub vlog_raw_bytes: u64,
    /// Encoded payload bytes on disk, frame headers excluded.
    ///
    /// ```
    /// # use kevy_embedded::{Config, Store};
    /// # let dir = kevy_tmpdir::TmpDir::new("tier-info-doc");
    /// # let s = Store::open(Config::default().with_persist(dir.path()).with_tier_budget(1 << 20))?;
    /// # s.set(b"cold", &[b'x'; 4096])?;
    /// # assert!(s.debug_force_demote(b"cold"));
    /// let c = s.tier_compression().unwrap();
    /// assert!(c.vlog_payload_bytes < c.vlog_raw_bytes); // compressed
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    pub vlog_payload_bytes: u64,
    /// Frame header bytes on disk (tag + LEB128 length per record).
    ///
    /// ```
    /// # use kevy_embedded::{Config, Store};
    /// # let dir = kevy_tmpdir::TmpDir::new("tier-info-doc");
    /// # let s = Store::open(Config::default().with_persist(dir.path()).with_tier_budget(1 << 20))?;
    /// # s.set(b"cold", &[b'x'; 4096])?;
    /// # assert!(s.debug_force_demote(b"cold"));
    /// // a tag byte, and 4096 as two LEB128 bytes
    /// assert_eq!(s.tier_compression().unwrap().vlog_frame_header_bytes, 3);
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    pub vlog_frame_header_bytes: u64,
    /// Dictionary bytes in memory.
    ///
    /// ```
    /// # use kevy_embedded::{Config, Store};
    /// # let dir = kevy_tmpdir::TmpDir::new("tier-info-doc");
    /// # let s = Store::open(Config::default().with_persist(dir.path()).with_tier_budget(1 << 20))?;
    /// # s.set(b"cold", &[b'x'; 4096])?;
    /// # assert!(s.debug_force_demote(b"cold"));
    /// // the first file has nothing to train a dictionary on
    /// assert_eq!(s.tier_compression().unwrap().vlog_dict_bytes, 0);
    /// # Ok::<(), kevy_embedded::KevyError>(())
    /// ```
    pub vlog_dict_bytes: u64,
}
