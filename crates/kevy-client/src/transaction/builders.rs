//! [`Transaction`]'s typed command builders.

use super::*;

// Typed builders. Each mirrors the same-named Connection method's
// argument shape; on EXEC the matching index in the returned Vec carries
// the raw `Reply` (use `exec_typed` for cursor-based typed decode).
//
// All builders return `&mut Self` so they can chain:
//     txn.set(k, v)?.incr(c)?.del(&[k2])?;

impl Transaction<'_> {
    /// Queue `SET key value`.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Transaction`].
    pub fn set(&mut self, key: &[u8], value: &[u8]) -> KevyResult<&mut Self> {
        self.queue_argv(vec3(b"SET", key, value))?;
        Ok(self)
    }

    /// Queue `GET key`.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Transaction`].
    pub fn get(&mut self, key: &[u8]) -> KevyResult<&mut Self> {
        self.queue_argv(vec2(b"GET", key))?;
        Ok(self)
    }

    /// Queue `DEL key [key ...]`.
    ///
    /// # Errors
    ///
    /// [`KevyError::InvalidInput`] when `keys` is empty; see [`Transaction`].
    pub fn del(&mut self, keys: &[&[u8]]) -> KevyResult<&mut Self> {
        if keys.is_empty() {
            return Err(KevyError::InvalidInput("Transaction::del needs at least one key".into()));
        }
        let mut args = Vec::with_capacity(keys.len() + 1);
        args.push(b"DEL".to_vec());
        args.extend(keys.iter().map(|k| k.to_vec()));
        self.queue_argv(args)?;
        Ok(self)
    }

    /// Queue `EXISTS key [key ...]`.
    ///
    /// # Errors
    ///
    /// [`KevyError::InvalidInput`] when `keys` is empty; see [`Transaction`].
    pub fn exists(&mut self, keys: &[&[u8]]) -> KevyResult<&mut Self> {
        if keys.is_empty() {
            return Err(KevyError::InvalidInput(
                "Transaction::exists needs at least one key".into(),
            ));
        }
        let mut args = Vec::with_capacity(keys.len() + 1);
        args.push(b"EXISTS".to_vec());
        args.extend(keys.iter().map(|k| k.to_vec()));
        self.queue_argv(args)?;
        Ok(self)
    }

    /// Queue `INCR key`.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Transaction`].
    pub fn incr(&mut self, key: &[u8]) -> KevyResult<&mut Self> {
        self.queue_argv(vec2(b"INCR", key))?;
        Ok(self)
    }

    /// Queue `INCRBY key delta`.
    ///
    /// # Errors
    ///
    /// The errors listed on [`Transaction`].
    pub fn incr_by(&mut self, key: &[u8], delta: i64) -> KevyResult<&mut Self> {
        let args = vec![b"INCRBY".to_vec(), key.to_vec(), delta.to_string().into_bytes()];
        self.queue_argv(args)?;
        Ok(self)
    }

    /// Queue `MGET key [key ...]`.
    ///
    /// # Errors
    ///
    /// [`KevyError::InvalidInput`] when `keys` is empty; see [`Transaction`].
    pub fn mget(&mut self, keys: &[&[u8]]) -> KevyResult<&mut Self> {
        if keys.is_empty() {
            return Err(KevyError::InvalidInput("Transaction::mget needs at least one key".into()));
        }
        let mut args = Vec::with_capacity(keys.len() + 1);
        args.push(b"MGET".to_vec());
        args.extend(keys.iter().map(|k| k.to_vec()));
        self.queue_argv(args)?;
        Ok(self)
    }

    /// Queue `MSET key value [key value ...]`.
    ///
    /// # Errors
    ///
    /// [`KevyError::InvalidInput`] when `pairs` is empty; see [`Transaction`].
    pub fn mset(&mut self, pairs: &[(&[u8], &[u8])]) -> KevyResult<&mut Self> {
        if pairs.is_empty() {
            return Err(KevyError::InvalidInput(
                "Transaction::mset needs at least one (key, value) pair".into(),
            ));
        }
        let mut args = Vec::with_capacity(pairs.len() * 2 + 1);
        args.push(b"MSET".to_vec());
        for (k, v) in pairs {
            args.push(k.to_vec());
            args.push(v.to_vec());
        }
        self.queue_argv(args)?;
        Ok(self)
    }
}
