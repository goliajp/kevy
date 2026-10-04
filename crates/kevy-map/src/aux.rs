//! A word per slot beside the table, for the owner's own bookkeeping.
//!
//! What a map's owner keeps about an entry but rarely reads — a cached
//! size, an access clock — would widen every slot if it lived in the value,
//! and a wider slot spans more cache lines on every lookup. The side lane
//! holds one `u64` per slot instead, allocated only once the owner asks for
//! it, and touched only by the owner's own calls: a lookup never reads it.
//!
//! A second lane, of `u32` stamps, is kept the same way for an owner that
//! needs one small number per entry (a write time, say) and asks for it on
//! its own.
//!
//! A slot's word and stamp start at zero when an entry takes the slot, and
//! move with the entry when the table grows.

use alloc_crate::boxed::Box;
use alloc_crate::vec;

use crate::map::KevyMap;

/// The side lanes, each allocated only once asked for. Boxed behind one
/// pointer in the map so that a map keeping neither stays its size.
#[derive(Clone, Default)]
pub(crate) struct Lanes {
    pub(crate) words: Option<Box<[u64]>>,
    pub(crate) stamps: Option<Box<[u32]>>,
}

impl Lanes {
    /// Zeroed lanes for `cap` slots, of the kinds `self` keeps.
    pub(crate) fn like(&self, cap: usize) -> Box<Lanes> {
        Box::new(Lanes {
            words: self.words.as_ref().map(|_| vec![0u64; cap].into_boxed_slice()),
            stamps: self.stamps.as_ref().map(|_| vec![0u32; cap].into_boxed_slice()),
        })
    }

    /// Move slot `from`'s word and stamp to slot `to` of `new`.
    #[inline]
    pub(crate) fn carry(&self, from: usize, new: &mut Lanes, to: usize) {
        if let (Some(old), Some(w)) = (&self.words, &mut new.words) {
            w[to] = old[from];
        }
        if let (Some(old), Some(s)) = (&self.stamps, &mut new.stamps) {
            s[to] = old[from];
        }
    }

    /// The lanes' bytes, as the allocator holds them.
    pub(crate) fn footprint(&self, cap: usize) -> usize {
        let words =
            if self.words.is_some() && cap > 0 { crate::malloc_footprint(cap * 8) } else { 0 };
        let stamps =
            if self.stamps.is_some() && cap > 0 { crate::malloc_footprint(cap * 4) } else { 0 };
        crate::malloc_footprint(core::mem::size_of::<Lanes>()) + words + stamps
    }
}

impl<K, V> KevyMap<K, V> {
    /// `cap - 1`, the probe's wraparound mask (`cap` is zero or a power of
    /// two; every probe returns early on an empty table).
    #[inline(always)]
    pub(crate) fn mask(&self) -> usize {
        self.cap.wrapping_sub(1)
    }

    /// Keep a side word per slot from now on; a no-op when already kept.
    /// Whether this call allocated the lane (so [`Self::footprint`] grew).
    ///
    /// ```
    /// let mut m: kevy_map::KevyMap<u64, &str> = kevy_map::KevyMap::new();
    /// m.insert(7, "seven");
    /// m.enable_aux();
    /// let slot = m.find_slot(&7).unwrap();
    /// assert_eq!(m.aux(slot), Some(0));
    /// *m.aux_mut(slot).unwrap() = 42;
    /// for i in 0..100 {
    ///     m.insert(100 + i, "grown");
    /// }
    /// // the word moved with its entry when the table grew
    /// assert_eq!(m.aux(m.find_slot(&7).unwrap()), Some(42));
    /// ```
    pub fn enable_aux(&mut self) -> bool {
        let cap = self.cap;
        let lanes = self.aux.get_or_insert_with(Box::default);
        if lanes.words.is_some() {
            return false;
        }
        lanes.words = Some(vec![0u64; cap].into_boxed_slice());
        true
    }

    /// Keep a `u32` stamp per slot from now on; a no-op when already kept.
    /// Whether this call allocated the lane.
    ///
    /// ```
    /// let mut m: kevy_map::KevyMap<u64, &str> = kevy_map::KevyMap::new();
    /// m.insert(7, "seven");
    /// m.enable_stamps();
    /// let slot = m.find_slot(&7).unwrap();
    /// *m.stamp_mut(slot).unwrap() = 1_700_000_000;
    /// for i in 0..100 {
    ///     m.insert(100 + i, "grown");
    /// }
    /// assert_eq!(m.stamp(m.find_slot(&7).unwrap()), Some(1_700_000_000));
    /// assert_eq!(m.stamp(m.find_slot(&100).unwrap()), Some(0));
    /// ```
    pub fn enable_stamps(&mut self) -> bool {
        let cap = self.cap;
        let lanes = self.aux.get_or_insert_with(Box::default);
        if lanes.stamps.is_some() {
            return false;
        }
        lanes.stamps = Some(vec![0u32; cap].into_boxed_slice());
        true
    }

    /// The side word of the entry at `slot`; `None` when the slot is empty
    /// or no side words are kept.
    #[inline]
    pub fn aux(&self, slot: usize) -> Option<u64> {
        let lane = self.aux.as_ref()?.words.as_ref()?;
        self.slot_is_full(slot).then(|| lane[slot])
    }

    /// The side word of the entry at `slot`, to change; `None` when the
    /// slot is empty or no side words are kept.
    #[inline]
    pub fn aux_mut(&mut self, slot: usize) -> Option<&mut u64> {
        // the lane first: most maps keep none, and then the slot is not read
        let kept = self.aux.as_ref().is_some_and(|l| l.words.is_some());
        let full = kept && self.slot_is_full(slot);
        self.aux.as_mut()?.words.as_mut().filter(|_| full).map(|lane| &mut lane[slot])
    }

    /// The stamp of the entry at `slot`; `None` when the slot is empty or
    /// no stamps are kept.
    #[inline]
    pub fn stamp(&self, slot: usize) -> Option<u32> {
        let lane = self.aux.as_ref()?.stamps.as_ref()?;
        self.slot_is_full(slot).then(|| lane[slot])
    }

    /// The stamp of the entry at `slot`, to change; `None` when the slot is
    /// empty or no stamps are kept.
    #[inline]
    pub fn stamp_mut(&mut self, slot: usize) -> Option<&mut u32> {
        let kept = self.aux.as_ref().is_some_and(|l| l.stamps.is_some());
        let full = kept && self.slot_is_full(slot);
        self.aux.as_mut()?.stamps.as_mut().filter(|_| full).map(|lane| &mut lane[slot])
    }

    /// Every entry with a stamp other than zero, as `(key, stamp)`.
    ///
    /// ```
    /// let mut m: kevy_map::KevyMap<u64, &str> = kevy_map::KevyMap::new();
    /// m.insert(1, "a");
    /// m.insert(2, "b");
    /// m.enable_stamps();
    /// *m.stamp_mut(m.find_slot(&2).unwrap()).unwrap() = 9;
    /// assert_eq!(m.stamped().collect::<Vec<_>>(), [(&2, 9)]);
    /// ```
    pub fn stamped(&self) -> impl Iterator<Item = (&K, u32)> + '_ {
        let lane = self.aux.as_ref().and_then(|l| l.stamps.as_deref()).unwrap_or(&[]);
        lane.iter()
            .enumerate()
            .filter(|(_, s)| **s != 0)
            .filter_map(move |(i, &s)| self.slot(i).map(|(k, _)| (k, s)))
    }

    /// The entry at `slot` and its side word, to change: the value from the
    /// slot array, the word from the side lane (`None` when none is kept).
    #[inline]
    pub fn slot_mut_aux(&mut self, slot: usize) -> Option<(&K, &mut V, Option<&mut u64>)> {
        if !self.slot_is_full(slot) {
            return None;
        }
        // SAFETY: a full slot holds an initialised pair; the word lives in a
        // separate allocation, so the two borrows are disjoint.
        let kv = unsafe { (*self.slots_ptr.as_ptr().add(slot)).assume_init_mut() };
        let word = self.aux.as_mut().and_then(|l| l.words.as_mut()).map(|lane| &mut lane[slot]);
        Some((&kv.0, &mut kv.1, word))
    }

    /// An entry has just taken `slot`: its side word and stamp start at
    /// zero.
    #[inline]
    pub(crate) fn reset_aux(&mut self, slot: usize) {
        if let Some(lanes) = &mut self.aux {
            if let Some(w) = &mut lanes.words {
                w[slot] = 0;
            }
            if let Some(s) = &mut lanes.stamps {
                s[slot] = 0;
            }
        }
    }

    /// The side lanes' bytes, as the allocator holds them.
    pub(crate) fn aux_footprint(&self) -> usize {
        self.aux.as_ref().map_or(0, |lanes| lanes.footprint(self.cap))
    }
}

// A map is 56 bytes, and every hash, set and sorted set holds one: a field
// added here is paid once per collection.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<KevyMap<u64, u64>>() == 56);
