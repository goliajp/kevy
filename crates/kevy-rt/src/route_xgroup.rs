//! The consumer-group context an `XREADGROUP` gather carries to each
//! per-stream sub-query.

use kevy_store::AckMode;

/// The `GROUP <name> <consumer>` (+ `NOACK`) context an `XREADGROUP`
/// gather carries to each per-stream sub-query.
///
/// ```
/// use kevy_rt::XGroupCtx;
/// use kevy_store::AckMode;
///
/// let ctx = XGroupCtx::new(b"workers".to_vec(), b"w1".to_vec()).with_ack(AckMode::NoAck);
/// assert_eq!(ctx.ack, AckMode::NoAck);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct XGroupCtx {
    /// Consumer-group name.
    ///
    /// ```
    /// let ctx = kevy_rt::XGroupCtx::new(b"workers".to_vec(), b"w1".to_vec());
    /// assert_eq!(ctx.group, b"workers");
    /// ```
    pub group: Vec<u8>,
    /// Consumer name within the group.
    ///
    /// ```
    /// let ctx = kevy_rt::XGroupCtx::new(b"workers".to_vec(), b"w1".to_vec());
    /// assert_eq!(ctx.consumer, b"w1");
    /// ```
    pub consumer: Vec<u8>,
    /// Whether deliveries enter the pending list (`NOACK` = they do not).
    ///
    /// ```
    /// use kevy_store::AckMode;
    ///
    /// // `XREADGROUP ... NOACK`: deliveries skip the pending list.
    /// let ctx = kevy_rt::XGroupCtx::new(b"g".to_vec(), b"c".to_vec()).with_ack(AckMode::NoAck);
    /// assert_eq!(ctx.ack, AckMode::NoAck);
    /// ```
    pub ack: AckMode,
}

impl XGroupCtx {
    /// Read as `consumer` of `group`, adding deliveries to the pending
    /// list (no `NOACK`).
    ///
    /// ```
    /// let ctx = kevy_rt::XGroupCtx::new(b"g".to_vec(), b"c".to_vec());
    /// assert_eq!(ctx.ack, kevy_store::AckMode::Pending);
    /// ```
    #[inline]
    #[must_use]
    pub fn new(group: Vec<u8>, consumer: Vec<u8>) -> Self {
        Self { group, consumer, ack: AckMode::Pending }
    }

    /// Set [`Self::ack`].
    ///
    /// ```
    /// use kevy_store::AckMode;
    /// let ctx = kevy_rt::XGroupCtx::new(b"g".to_vec(), b"c".to_vec()).with_ack(AckMode::NoAck);
    /// assert_eq!(ctx.ack, AckMode::NoAck);
    /// ```
    #[inline]
    #[must_use]
    pub fn with_ack(mut self, ack: AckMode) -> Self {
        self.ack = ack;
        self
    }
}
