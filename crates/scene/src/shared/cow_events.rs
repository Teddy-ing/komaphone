//! Chunked copy-on-write accepted event log (`CHUNK_SIZE = 256`).
//!
//! Avoids O(N) `AcceptedOp` / `Stroke` cloning when `WorldState` is cloned for
//! optimistic edits or worker handoffs: `clone()` copies only `O(N / 256)` chunk
//! `Arc` handles, and `push()` appends in-place when the last chunk is uniquely
//! owned (`Arc::get_mut`) and below `CHUNK_SIZE`, otherwise sealing it and
//! starting a fresh chunk in O(1) with zero `AcceptedOp` clones.
use std::iter::FusedIterator;
use std::sync::Arc;

use serde::de::{Deserializer, SeqAccess, Visitor};
use serde::ser::{SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};

use super::{AcceptedOp, MAX_EVENT_PAGE};

/// Maximum accepted operations per chunk (`256`, matching `MAX_EVENT_PAGE`).
pub const CHUNK_SIZE: usize = MAX_EVENT_PAGE;

/// Chunked copy-on-write event log with byte-identical flat JSON array serialization.
#[derive(Debug)]
pub struct CowEventLog {
    chunks: Vec<Arc<Vec<AcceptedOp>>>,
    starts: Vec<usize>,
    total: usize,
}

impl Clone for CowEventLog {
    fn clone(&self) -> Self {
        Self { chunks: self.chunks.iter().map(Arc::clone).collect(), starts: self.starts.clone(), total: self.total }
    }
}

impl Default for CowEventLog {
    fn default() -> Self {
        Self::new()
    }
}

impl CowEventLog {
    /// Creates an empty event log.
    pub const fn new() -> Self {
        Self { chunks: Vec::new(), starts: Vec::new(), total: 0 }
    }

    /// Returns the total number of retained events.
    pub const fn len(&self) -> usize {
        self.total
    }

    /// Returns `true` when no events are retained.
    pub const fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// Returns the number of internal COW chunks.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Appends one accepted operation in O(1) amortized time without cloning
    /// any previously stored `AcceptedOp`.
    pub fn push(&mut self, op: AcceptedOp) {
        if let Some(last) = self.chunks.last_mut()
            && last.len() < CHUNK_SIZE
            && let Some(vec) = Arc::get_mut(last)
        {
            vec.push(op);
            self.total = self.total.saturating_add(1);
            return;
        }
        let start = self.total;
        self.starts.push(start);
        self.chunks.push(Arc::new(vec![op]));
        self.total = self.total.saturating_add(1);
    }

    fn locate(&self, index: usize) -> Option<(usize, usize)> {
        if index >= self.total {
            return None;
        }
        let chunk_idx = match self.starts.binary_search(&index) {
            Ok(i) => i,
            Err(i) => i.checked_sub(1)?,
        };
        let start = *self.starts.get(chunk_idx)?;
        let in_chunk = index.checked_sub(start)?;
        Some((chunk_idx, in_chunk))
    }

    /// Returns the event at zero-based offset `index` within the retained log.
    pub fn get(&self, index: usize) -> Option<&AcceptedOp> {
        let (chunk_idx, in_chunk) = self.locate(index)?;
        self.chunks.get(chunk_idx)?.get(in_chunk)
    }

    /// Returns a contiguous slice starting at `start` up to `limit` events within
    /// the single chunk containing `start` (or `&[]` when `start == self.len()`).
    pub fn slice_from(&self, start: usize, limit: usize) -> Option<&[AcceptedOp]> {
        if start > self.total {
            return None;
        }
        if start == self.total || limit == 0 {
            return Some(&[]);
        }
        let (chunk_idx, in_chunk) = self.locate(start)?;
        let chunk = self.chunks.get(chunk_idx)?;
        let avail = chunk.len().saturating_sub(in_chunk);
        let take = limit.min(avail);
        chunk.get(in_chunk..in_chunk.saturating_add(take))
    }

    /// Returns a zero-allocation iterator over all retained events in order.
    pub fn iter(&self) -> EventRangeIter<'_> {
        EventRangeIter { chunks: &self.chunks, chunk_idx: 0, in_chunk: 0, remaining: self.total }
    }

    /// Returns a zero-allocation `ExactSizeIterator` over `start..end` crossing
    /// chunk and fork boundaries seamlessly.
    pub fn iter_range(&self, start: usize, end: usize) -> Option<EventRangeIter<'_>> {
        if start > end || end > self.total {
            return None;
        }
        let remaining = end - start;
        if remaining == 0 {
            return Some(EventRangeIter { chunks: &self.chunks, chunk_idx: self.chunks.len(), in_chunk: 0, remaining: 0 });
        }
        let (chunk_idx, in_chunk) = self.locate(start)?;
        Some(EventRangeIter { chunks: &self.chunks, chunk_idx, in_chunk, remaining })
    }

    /// Returns `true` when both logs share the same `Arc` chunk at `chunk_idx`.
    pub fn chunk_ptr_eq(&self, other: &Self, chunk_idx: usize) -> bool {
        self.chunks.get(chunk_idx).zip(other.chunks.get(chunk_idx)).is_some_and(|(a, b)| Arc::ptr_eq(a, b))
    }
}

impl PartialEq for CowEventLog {
    fn eq(&self, other: &Self) -> bool {
        self.total == other.total && self.iter().eq(other.iter())
    }
}

impl Serialize for CowEventLog {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.total))?;
        for op in self.iter() {
            seq.serialize_element(op)?;
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for CowEventLog {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct LogVisitor;

        impl<'de> Visitor<'de> for LogVisitor {
            type Value = CowEventLog;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a sequence of accepted operations")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
                let mut log = CowEventLog::new();
                while let Some(op) = seq.next_element()? {
                    log.push(op);
                }
                Ok(log)
            }
        }

        deserializer.deserialize_seq(LogVisitor)
    }
}

/// Zero-allocation `ExactSizeIterator` over a contiguous revision range of a [`CowEventLog`],
/// crossing chunk and fork-sealed boundaries seamlessly.
#[derive(Debug, Clone)]
pub struct EventRangeIter<'a> {
    chunks: &'a [Arc<Vec<AcceptedOp>>],
    chunk_idx: usize,
    in_chunk: usize,
    remaining: usize,
}

impl<'a> Iterator for EventRangeIter<'a> {
    type Item = &'a AcceptedOp;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        while let Some(chunk) = self.chunks.get(self.chunk_idx) {
            if let Some(item) = chunk.get(self.in_chunk) {
                self.in_chunk = self.in_chunk.saturating_add(1);
                self.remaining = self.remaining.saturating_sub(1);
                return Some(item);
            }
            self.chunk_idx = self.chunk_idx.saturating_add(1);
            self.in_chunk = 0;
        }
        self.remaining = 0;
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for EventRangeIter<'_> {
    fn len(&self) -> usize {
        self.remaining
    }
}

impl FusedIterator for EventRangeIter<'_> {}

impl<'a> IntoIterator for &'a CowEventLog {
    type Item = &'a AcceptedOp;
    type IntoIter = EventRangeIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
