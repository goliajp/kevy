//! A key's digest: one 64-bit FNV-1a over the key, its type and its value
//! in a canonical order, so two stores holding the same data agree on it
//! whatever order they built it in. Every variable-length byte string is
//! folded after its length and every sequence after its count, so data
//! whose items split differently (`{"ab": "c"}` and `{"a": "bc"}`) never
//! share a digest by construction.

#[cfg(not(feature = "std"))]
use crate::nostd_prelude::*;

use crate::Store;

const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

struct Fnv(u64);

impl Fnv {
    fn raw(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }

    fn u64(&mut self, n: u64) {
        self.raw(&n.to_le_bytes());
    }

    fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        self.raw(b);
    }
}

impl Store {
    /// The digest of `key`: its name, its type and its value in canonical
    /// order — hash fields and set members sorted, a sorted set by score
    /// then member, a list in its order, an array by index, a stream's
    /// entries, last ID and consumer groups (by name, with each one's
    /// position and pending IDs and owners; delivery times and counts
    /// follow the clock and stay out). The TTL is not part of it. A
    /// missing key digests as its name and type `none`.
    ///
    /// ```
    /// let mut a = kevy_store::Store::new();
    /// a.hset(b"h", &[(b"ab".as_slice(), b"c".as_slice())])?;
    /// let mut b = kevy_store::Store::new();
    /// b.hset(b"h", &[(b"a".as_slice(), b"bc".as_slice())])?;
    /// assert_ne!(a.digest(b"h"), b.digest(b"h"));
    /// b.hdel(b"h", &[b"a".as_slice()])?;
    /// b.hset(b"h", &[(b"ab".as_slice(), b"c".as_slice())])?;
    /// assert_eq!(a.digest(b"h"), b.digest(b"h"));
    /// # Ok::<(), kevy_store::StoreError>(())
    /// ```
    pub fn digest(&mut self, key: &[u8]) -> u64 {
        let mut h = Fnv(FNV_OFFSET);
        h.bytes(key);
        let ty = self.type_of(key);
        h.bytes(ty.as_bytes());
        match ty {
            "string" => self.digest_string(key, &mut h),
            "hash" => self.digest_hash(key, &mut h),
            "list" => self.digest_list(key, &mut h),
            "set" => self.digest_set(key, &mut h),
            "zset" => self.digest_zset(key, &mut h),
            "array" => self.digest_array(key, &mut h),
            "stream" => self.digest_stream(key, &mut h),
            _ => {}
        }
        h.0
    }

    fn digest_string(&mut self, key: &[u8], h: &mut Fnv) {
        if let Ok(Some(v)) = self.get(key) {
            h.bytes(&v);
        }
    }

    fn digest_hash(&mut self, key: &[u8], h: &mut Fnv) {
        if let Ok(flat) = self.hgetall(key) {
            let mut pairs: Vec<(&[u8], &[u8])> =
                flat.chunks(2).map(|c| (c[0].as_slice(), c[1].as_slice())).collect();
            pairs.sort_unstable();
            h.u64(pairs.len() as u64);
            for (f, v) in pairs {
                h.bytes(f);
                h.bytes(v);
            }
        }
    }

    fn digest_list(&mut self, key: &[u8], h: &mut Fnv) {
        if let Ok(items) = self.lrange(key, 0, -1) {
            h.u64(items.len() as u64);
            for i in &items {
                h.bytes(i);
            }
        }
    }

    fn digest_set(&mut self, key: &[u8], h: &mut Fnv) {
        if let Ok(mut ms) = self.smembers(key) {
            ms.sort_unstable();
            h.u64(ms.len() as u64);
            for m in &ms {
                h.bytes(m);
            }
        }
    }

    fn digest_zset(&mut self, key: &[u8], h: &mut Fnv) {
        if let Ok(items) = self.zrange(key, 0, -1) {
            h.u64(items.len() as u64);
            for (member, score) in &items {
                h.u64(score.to_bits());
                h.bytes(member);
            }
        }
    }

    fn digest_array(&mut self, key: &[u8], h: &mut Fnv) {
        if let Ok(Some(a)) = self.array(key) {
            let mut text = Vec::new();
            h.u64(a.count());
            for (i, v) in a.range(0, crate::ARRAY_MAX_INDEX) {
                h.u64(i);
                h.bytes(crate::array_text(v, &mut text));
            }
            h.u64(a.cursor());
        }
    }

    fn digest_stream(&mut self, key: &[u8], h: &mut Fnv) {
        let Ok(Some(st)) = self.stream_view(key) else { return };
        h.u64(st.length());
        for (id, fields) in st.entries() {
            h.u64(id.ms);
            h.u64(id.seq);
            h.u64(fields.len() as u64);
            for (f, v) in fields {
                h.bytes(f.as_slice());
                h.bytes(v.as_slice());
            }
        }
        let last = st.last_id();
        h.u64(last.ms);
        h.u64(last.seq);
        let mut groups = st.export_groups();
        groups.sort_by(|a, b| a.name.cmp(&b.name));
        h.u64(groups.len() as u64);
        for g in groups {
            h.bytes(&g.name);
            h.u64(g.last_delivered.0);
            h.u64(g.last_delivered.1);
            h.u64(g.pel.len() as u64);
            for (ms, seq, consumer, _, _) in g.pel {
                h.u64(ms);
                h.u64(seq);
                h.bytes(&consumer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{MissingStream, Store, XAddIdSpec};

    fn two(build: impl Fn(&mut Store, &[&[u8]])) -> (u64, u64) {
        let (mut a, mut b) = (Store::new(), Store::new());
        build(&mut a, &[b"ab", b"c"]);
        build(&mut b, &[b"a", b"bc"]);
        (a.digest(b"k"), b.digest(b"k"))
    }

    #[test]
    fn items_split_differently_never_share_a_digest() {
        let pairs = [
            two(|s, i| {
                s.rpush(b"k", i).unwrap();
            }),
            two(|s, i| {
                s.sadd(b"k", i).unwrap();
            }),
            two(|s, i| {
                s.zadd(b"k", &[(1.0, i[0]), (2.0, i[1])]).unwrap();
            }),
            two(|s, i| {
                s.hset(b"k", &[(i[0], i[1])]).unwrap();
            }),
            two(|s, i| {
                let f = vec![(i[0].to_vec(), i[1].to_vec())];
                s.xadd(b"k", XAddIdSpec::AutoAll, f, MissingStream::Create, 1).unwrap();
            }),
        ];
        for (n, (a, b)) in pairs.iter().enumerate() {
            assert_ne!(a, b, "case {n}");
        }
    }

    #[test]
    fn the_same_content_built_in_another_order_shares_its_digest() {
        let (mut a, mut b) = (Store::new(), Store::new());
        a.sadd(b"k", &[b"x".as_slice(), b"y", b"z"]).unwrap();
        b.sadd(b"k", &[b"z".as_slice(), b"x", b"y"]).unwrap();
        assert_eq!(a.digest(b"k"), b.digest(b"k"));
        a.hset(b"h", &[(b"f".as_slice(), b"1".as_slice()), (b"g", b"2")]).unwrap();
        b.hset(b"h", &[(b"g".as_slice(), b"2".as_slice()), (b"f", b"1")]).unwrap();
        assert_eq!(a.digest(b"h"), b.digest(b"h"));
        assert_ne!(a.digest(b"k"), a.digest(b"h"));
        assert_eq!(a.digest(b"none"), b.digest(b"none"));
    }
}
