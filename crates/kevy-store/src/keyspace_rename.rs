//! `RENAME` and `RENAMENX` on one shard.

use crate::{RenameOutcome, SmallBytes, Store, StoreError, now_ns};

impl Store {
    /// `RENAME`: move `src`'s value and TTL to `dst`, replacing whatever
    /// `dst` held. Atomic on this shard. Returns the outcome so the
    /// dispatch layer can emit the right RESP frame (`+OK` or `-ERR no
    /// such key`).
    ///
    /// Cross-shard rename is the runtime's job — by the time this is
    /// called, both `src` and `dst` are guaranteed to live on the same
    /// shard. See `kevy-rt::start_rename` for the cross-shard split.
    ///
    /// # Panics
    ///
    /// If `src` holds a cold value kept in a row segment that cannot be read
    /// back; [`Self::try_rename`] reports that as an error instead.
    pub fn rename(&mut self, src: &[u8], dst: &[u8]) -> RenameOutcome {
        self.try_rename(src, dst).expect("a cold value could not be read back")
    }

    /// [`Self::rename`], reporting a cold value it cannot read back.
    ///
    /// # Errors
    ///
    /// [`StoreError::ColdUnreadable`] when `src` is kept in a row segment
    /// that cannot be read back; nothing moves then.
    pub fn try_rename(&mut self, src: &[u8], dst: &[u8]) -> Result<RenameOutcome, StoreError> {
        self.rename_if(src, dst, false)
    }

    /// `RENAMENX`: [`Self::rename`], except that a live `dst` refuses the
    /// move with [`RenameOutcome::DstExists`] (`:0`), as does renaming a
    /// key onto itself.
    ///
    /// # Panics
    ///
    /// As [`Self::rename`]; [`Self::try_rename_nx`] reports it instead.
    pub fn rename_nx(&mut self, src: &[u8], dst: &[u8]) -> RenameOutcome {
        self.try_rename_nx(src, dst).expect("a cold value could not be read back")
    }

    /// [`Self::rename_nx`], reporting a cold value it cannot read back.
    ///
    /// # Errors
    ///
    /// As [`Self::try_rename`].
    pub fn try_rename_nx(&mut self, src: &[u8], dst: &[u8]) -> Result<RenameOutcome, StoreError> {
        self.rename_if(src, dst, true)
    }

    fn rename_if(&mut self, src: &[u8], dst: &[u8], nx: bool) -> Result<RenameOutcome, StoreError> {
        let now = now_ns();
        if !self.reap(src, now) {
            return Ok(RenameOutcome::NoSuchSrc);
        }
        self.promote_seg_stub(src)?;
        if src == dst {
            // Redis 6+ semantics: same-key rename is a no-op `+OK`.
            // (RENAMENX same-key returns `:0` per Redis since dst
            // technically already exists at src's address.)
            return Ok(if nx { RenameOutcome::DstExists } else { RenameOutcome::Renamed });
        }
        if nx {
            // Reap dst before the existence test so a TTL-expired dst
            // doesn't block the rename.
            let dst_live = self.reap(dst, now) && self.map.contains_key(dst);
            if dst_live {
                return Ok(RenameOutcome::DstExists);
            }
        }
        // Take src's entry out — keepalive form: the entry (and any
        // cold stub inside it) is re-homed intact, so RENAME moves a
        // cold key WITHOUT reading its value and without crediting its
        // record dead. Preserves TTL across rename, matching Redis.
        let Some(entry) = self.take_entry_keepalive(src) else {
            return Ok(RenameOutcome::NoSuchSrc);
        };
        // Drop any pre-existing dst (overwrite semantics). reap above
        // already handled TTL-expired dst, but the live-dst case still
        // needs removal.
        self.remove_entry(dst);
        // The record's embedded key is stale now — register the
        // forward pointer compaction resolves through (and re-account
        // the stub cost for dst's key heap bytes).
        self.tier_note_renamed(&entry.value, src, dst);
        self.insert_entry(SmallBytes::from_vec(dst.to_vec()), entry);
        Ok(RenameOutcome::Renamed)
    }

    /// A seg-backed stub is keyed by its row key inside the segment — the
    /// vlog's rename forward-pointer cannot express it. Materialize it
    /// first; the segment record strands.
    fn promote_seg_stub(&mut self, src: &[u8]) -> Result<(), StoreError> {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some(e) = self.map.get(src)
            && matches!(&e.value, crate::value::Value::Cold(c) if c.is_seg())
        {
            self.promote_in_place(src)?;
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let _ = src;
        Ok(())
    }
}
