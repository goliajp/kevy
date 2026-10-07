//! Row write stamps for declared tables: which prefixes the shards stamp,
//! the clock records that date the writes in the AOF and the replication
//! stream, and the freshness count `TABLE.VERIFY … SINCE` reports.

use kevy_store::RowFreshness;

use crate::store::{Store, lock_write};
use crate::{KevyError, KevyResult};

impl Store {
    /// Give every shard the declared tables' prefixes to stamp. A primary
    /// stamps by the wall clock; a replica takes its primary's clock
    /// records.
    pub(crate) fn sync_table_stamps(&self) {
        let prefixes: Vec<Vec<u8>> = {
            let g = self.tables.catalog.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.iter().map(|t| t.prefix.clone()).collect()
        };
        #[cfg(all(feature = "replicate", not(target_arch = "wasm32")))]
        let replica = self.is_replica();
        #[cfg(not(all(feature = "replicate", not(target_arch = "wasm32"))))]
        let replica = false;
        for shard in self.shards.iter() {
            let mut g = lock_write(shard);
            g.store.set_stamped_prefixes(prefixes.clone());
            if !replica {
                g.store.set_stamp_clock_live();
            }
        }
    }

    /// How table `name`'s rows stand against their write stamps: how many,
    /// how many last written before `since_ms` (Unix ms), how many never
    /// stamped (written before the table existed, or before this version),
    /// and the oldest stamp.
    ///
    /// ```
    /// use kevy_embedded::{Config, Store};
    /// let store = Store::open(Config::default())?;
    /// let spec = kevy_index::parse_table_declare(&[
    ///     b"TABLE.DECLARE", b"t", b"PREFIX", b"t:", b"PK", b"id", b"COLUMN", b"id", b"i64",
    /// ])?;
    /// store.table_declare(spec)?;
    /// store.hset(b"t:1", &[(b"id", b"1")])?;
    /// let f = store.table_freshness(b"t", 0)?;
    /// assert_eq!((f.rows, f.not_written_since, f.unstamped), (1, 0, 0));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `KevyError::NotFound` when no table named `name` is declared.
    pub fn table_freshness(&self, name: &[u8], since_ms: u64) -> KevyResult<RowFreshness> {
        let prefix = {
            let g = self.tables.catalog.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.get(name).map(|t| t.prefix.clone())
        }
        .ok_or_else(|| KevyError::NotFound("no such table".into()))?;
        let mut total = RowFreshness::default();
        for shard in self.shards.iter() {
            let f = lock_write(shard).store.row_freshness(&prefix, since_ms);
            total.rows += f.rows;
            total.not_written_since += f.not_written_since;
            total.unstamped += f.unstamped;
            if f.oldest_secs != 0 && (total.oldest_secs == 0 || f.oldest_secs < total.oldest_secs) {
                total.oldest_secs = f.oldest_secs;
            }
        }
        Ok(total)
    }
}

#[cfg(all(test, feature = "persist"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::{AppendFsync, Config, Store};

    fn now_ms() -> u64 {
        let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        u64::try_from(d.as_millis()).unwrap()
    }

    fn verify(s: &Store, since: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let argv: Vec<Vec<u8>> =
            ["TABLE.VERIFY", "t", "SINCE", since].iter().map(|p| p.as_bytes().to_vec()).collect();
        s.dispatch_argv(&argv, &mut out);
        out
    }

    /// Stamps survive a reopen through the AOF's clock records, a row
    /// from before the table stays unstamped, and the wire form reports
    /// the same numbers.
    #[test]
    fn table_rows_keep_their_stamps_across_a_reopen() {
        let dir = kevy_tmpdir::unique_dir("table-stamps");
        let cfg = || {
            Config::default()
                .with_shards(4)
                .with_persist(&dir)
                .with_ttl_reaper_manual()
                .with_appendfsync(AppendFsync::Always)
        };
        let before = now_ms();
        let oldest = {
            let s = Store::open(cfg()).unwrap();
            s.hset(b"t:pre", &[(b"id", b"0")]).unwrap();
            let spec = kevy_index::parse_table_declare(&[
                b"TABLE.DECLARE",
                b"t",
                b"PREFIX",
                b"t:",
                b"PK",
                b"id",
                b"COLUMN",
                b"id",
                b"i64",
            ])
            .unwrap();
            s.table_declare(spec).unwrap();
            for i in 0..20 {
                s.hset(format!("t:{i}").as_bytes(), &[(b"id", b"1")]).unwrap();
            }
            let f = s.table_freshness(b"t", before).unwrap();
            assert_eq!((f.rows, f.not_written_since, f.unstamped), (21, 0, 1));
            assert!(u64::from(f.oldest_secs) * 1000 + 1000 >= before);
            let wire = verify(&s, &before.to_string());
            let text = String::from_utf8_lossy(&wire).into_owned();
            assert!(text.contains("$4\r\nrows\r\n$2\r\n21\r\n"), "{text}");
            assert!(text.contains("$9\r\nunstamped\r\n$1\r\n1\r\n"), "{text}");
            assert!(verify(&s, "soon").starts_with(b"-ERR SINCE"));
            f.oldest_secs
        };
        let s = Store::open(cfg()).unwrap();
        let f = s.table_freshness(b"t", before).unwrap();
        assert_eq!((f.rows, f.unstamped, f.oldest_secs), (21, 1, oldest));
        assert_eq!(s.table_freshness(b"t", now_ms() + 5_000).unwrap().not_written_since, 20);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
