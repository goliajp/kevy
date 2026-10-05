//! What a chunk holds: one value kept in the directory entry itself, or a
//! shared [`Slots`] once it holds two. A sparse array whose chunks hold a
//! value each pays for no bitmap, no shared box and no value vector per
//! value.

use alloc::sync::Arc;

use crate::slots::{Down, Slots, Up};

pub(crate) enum Body<V> {
    /// Only between taking a chunk's last value and dropping the chunk.
    Empty,
    /// One value at an offset.
    One(u8, V),
    /// Two values or more, shared copy-on-write.
    Many(Arc<Slots<V>>),
}

impl<V: Clone> Clone for Body<V> {
    /// A shared chunk is shared again; a single value is copied.
    fn clone(&self) -> Self {
        match self {
            Body::Empty => Body::Empty,
            Body::One(off, v) => Body::One(*off, v.clone()),
            Body::Many(s) => Body::Many(Arc::clone(s)),
        }
    }
}

impl<V> Body<V> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Body::Empty => 0,
            Body::One(..) => 1,
            Body::Many(s) => s.len(),
        }
    }

    pub(crate) fn get(&self, off: u32) -> Option<&V> {
        match self {
            Body::One(o, v) if u32::from(*o) == off => Some(v),
            Body::Many(s) => s.get(off),
            _ => None,
        }
    }

    /// The highest occupied offset at or below `from`, with its value.
    pub(crate) fn prev_at(&self, from: u32) -> Option<(u32, &V)> {
        match self {
            Body::One(o, v) if u32::from(*o) <= from => Some((u32::from(*o), v)),
            Body::Many(s) => s.prev_at(from),
            _ => None,
        }
    }

    /// The values in `lo..=hi`, in offset order.
    pub(crate) fn span_values(&self, lo: u32, hi: u32) -> &[V] {
        match self {
            Body::One(o, v) if (lo..=hi).contains(&u32::from(*o)) => core::slice::from_ref(v),
            Body::Many(s) => s.span_values(lo, hi),
            _ => &[],
        }
    }

    pub(crate) fn up(&self, from: u32) -> Up<'_, V> {
        match self {
            Body::One(o, v) => Up::one(u32::from(*o), v, from),
            Body::Many(s) => Up::new(s, from),
            Body::Empty => unreachable!("an empty chunk is dropped before any walk"),
        }
    }

    pub(crate) fn down(&self, from: u32) -> Down<'_, V> {
        match self {
            Body::One(o, v) => Down::one(u32::from(*o), v, from),
            Body::Many(s) => Down::new(s, from),
            Body::Empty => unreachable!("an empty chunk is dropped before any walk"),
        }
    }
}

impl<V: Clone> Body<V> {
    /// Set `off` to `v`; the value it held.
    pub(crate) fn insert(&mut self, off: u32, v: V) -> Option<V> {
        match self {
            Body::One(o, old) if u32::from(*o) == off => Some(core::mem::replace(old, v)),
            Body::Many(s) => Arc::make_mut(s).insert(off, v),
            Body::Empty => {
                *self = Body::One(off as u8, v);
                None
            }
            Body::One(..) => {
                let Body::One(o, first) = core::mem::replace(self, Body::Empty) else {
                    unreachable!("matched above")
                };
                let mut s = Slots::new();
                s.insert(u32::from(o), first);
                s.insert(off, v);
                *self = Body::Many(Arc::new(s));
                None
            }
        }
    }

    /// Clear `off`; its value.
    pub(crate) fn remove(&mut self, off: u32) -> Option<V> {
        match self {
            Body::One(o, _) if u32::from(*o) == off => {
                let Body::One(_, v) = core::mem::replace(self, Body::Empty) else {
                    unreachable!("matched above")
                };
                Some(v)
            }
            Body::Many(s) if s.get(off).is_some() => {
                let old = Arc::make_mut(s).remove(off);
                self.shrink();
                old
            }
            _ => None,
        }
    }

    /// A block left holding one value goes back to holding it in place.
    fn shrink(&mut self) {
        if let Body::Many(s) = self
            && s.len() == 1
        {
            let (off, v) = s.prev_at(255).expect("one value");
            *self = Body::One(off as u8, v.clone());
        }
    }

    /// Drop every value in `lo..=hi`; how many there were.
    pub(crate) fn remove_span(&mut self, lo: u32, hi: u32) -> usize {
        match self {
            Body::One(o, _) if (lo..=hi).contains(&u32::from(*o)) => {
                *self = Body::Empty;
                1
            }
            Body::Many(s) if s.next_at(lo).is_some_and(|(o, _)| o <= hi) => {
                let gone = Arc::make_mut(s).remove_span(lo, hi);
                self.shrink();
                gone
            }
            _ => 0,
        }
    }
}
