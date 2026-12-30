//! Persistent copy-on-write B+-Tree map (`B = 16`) with structural sharing.
//!
//! Designed for `WorldState` (`strokes`, `media`, `patches`, `tours`, `receipts`)
//! and `WorldSceneIndex` so cloning a 15k–65k-entry map is O(1) (`Arc::clone`),
//! while `insert`, `get_mut`, and `remove` path-copy at most ~4 internal/leaf
//! nodes and clone only the single touched `Arc<V>` value.
use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fmt;
use std::iter::FusedIterator;
use std::marker::PhantomData;
use std::ops::{Bound, Index, RangeBounds};
use std::sync::Arc;

use serde::de::{Deserializer, MapAccess, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};

/// Minimum branching degree (`B = 16`).
pub const COW_MAP_B: usize = 16;
const MIN_KEYS: usize = COW_MAP_B - 1;
const MAX_KEYS: usize = 2 * COW_MAP_B - 1;

enum Node<K, V> {
    Leaf {
        keys: Vec<K>,
        values: Vec<Arc<V>>,
    },
    Internal {
        /// Separator keys: all keys in `children[i]` are `< keys[i]`,
        /// and all keys in `children[i + 1]` are `>= keys[i]`.
        /// Invariant: `children.len() == keys.len() + 1`.
        keys: Vec<K>,
        children: Vec<Arc<Node<K, V>>>,
    },
}

impl<K: Clone, V> Clone for Node<K, V> {
    fn clone(&self) -> Self {
        match self {
            Self::Leaf { keys, values } => Self::Leaf { keys: keys.clone(), values: values.iter().map(Arc::clone).collect() },
            Self::Internal { keys, children } => Self::Internal { keys: keys.clone(), children: children.iter().map(Arc::clone).collect() },
        }
    }
}

impl<K, V> Node<K, V> {
    fn key_len(&self) -> usize {
        match self {
            Self::Leaf { keys, .. } | Self::Internal { keys, .. } => keys.len(),
        }
    }
}

#[inline]
fn child_index<K, Q>(keys: &[K], target: &Q) -> usize
where
    K: Borrow<Q>,
    Q: Ord + ?Sized,
{
    match keys.binary_search_by(|k| k.borrow().cmp(target)) {
        Ok(i) => i + 1,
        Err(i) => i,
    }
}

/// Persistent copy-on-write ordered map backed by an `Arc`-shared B+-Tree (`B = 16`).
///
/// Keys remain strictly sorted in `Ord` order, producing byte-identical JSON
/// serialization and `canonical_hash()` output compared to `BTreeMap<K, V>`.
pub struct CowMap<K, V> {
    root: Option<Arc<Node<K, V>>>,
    len: usize,
}

impl<K, V> Clone for CowMap<K, V> {
    fn clone(&self) -> Self {
        Self { root: self.root.as_ref().map(Arc::clone), len: self.len }
    }
}

impl<K, V> Default for CowMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> CowMap<K, V> {
    /// Creates an empty `CowMap`.
    pub const fn new() -> Self {
        Self { root: None, len: 0 }
    }

    /// Returns the number of entries in the map.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the map contains no entries.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Removes all entries from the map.
    pub fn clear(&mut self) {
        self.root = None;
        self.len = 0;
    }

    /// Returns `true` when both maps share the exact same root `Arc` pointer
    /// (or are both empty).
    pub fn root_ptr_eq(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Returns an iterator over `(&K, &V)` in strictly ascending key order.
    pub fn iter(&self) -> Iter<'_, K, V> {
        Iter(self.iter_arc())
    }

    /// Returns an iterator over `(&K, &Arc<V>)` in strictly ascending key order.
    pub fn iter_arc(&self) -> IterArc<'_, K, V> {
        IterArc::new(self)
    }

    /// Returns an iterator over `&K` in strictly ascending key order.
    pub fn keys(&self) -> Keys<'_, K, V> {
        Keys(self.iter_arc())
    }

    /// Returns an iterator over `&V` in strictly ascending key order.
    pub fn values(&self) -> Values<'_, K, V> {
        Values(self.iter_arc())
    }

    /// Returns the smallest `(&K, &V)` entry if non-empty.
    pub fn first_key_value(&self) -> Option<(&K, &V)> {
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Leaf { keys, values } => return keys.first().zip(values.first().map(Arc::as_ref)),
                Node::Internal { children, .. } => node = children.first()?.as_ref(),
            }
        }
    }

    /// Returns the largest `(&K, &V)` entry if non-empty.
    pub fn last_key_value(&self) -> Option<(&K, &V)> {
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Leaf { keys, values } => return keys.last().zip(values.last().map(Arc::as_ref)),
                Node::Internal { children, .. } => node = children.last()?.as_ref(),
            }
        }
    }
}

impl<K: Ord, V> CowMap<K, V> {
    /// Returns a reference to the value corresponding to `key`.
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get_arc(key).map(Arc::as_ref)
    }

    /// Returns a reference to the shared `Arc<V>` corresponding to `key`.
    pub fn get_arc<Q>(&self, key: &Q) -> Option<&Arc<V>>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get_key_arc(key).map(|(_, value)| value)
    }

    /// Returns references to the stored `(&K, &V)` pair corresponding to `key`.
    pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get_key_arc(key).map(|(k, v)| (k, v.as_ref()))
    }

    fn get_key_arc<Q>(&self, key: &Q) -> Option<(&K, &Arc<V>)>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Internal { keys, children } => {
                    let idx = child_index(keys, key);
                    node = children.get(idx)?.as_ref();
                }
                Node::Leaf { keys, values } => {
                    let idx = keys.binary_search_by(|k| k.borrow().cmp(key)).ok()?;
                    return keys.get(idx).zip(values.get(idx));
                }
            }
        }
    }

    /// Returns `true` if the map contains a value for `key`.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get_arc(key).is_some()
    }

    /// Returns a double-bounded sorted iterator over `(&K, &V)` entries whose keys fall within `range`.
    /// Unlike `BTreeMap::range`, an inverted or empty range returns an empty iterator instead of panicking.
    pub fn range<Q, R>(&self, range: R) -> Range<'_, K, V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
        R: RangeBounds<Q>,
    {
        Range::new(self, range)
    }
}

impl<K: Ord + Clone, V> CowMap<K, V> {
    /// Converts a `BTreeMap<K, V>` into a `CowMap<K, V>` without cloning values.
    pub fn from_btree_map(map: BTreeMap<K, V>) -> Self {
        let mut out = Self::new();
        for (k, v) in map {
            out.insert_arc(k, Arc::new(v));
        }
        out
    }

    /// Inserts an already-wrapped `Arc<V>`, returning any replaced `Arc<V>`.
    pub fn insert_arc(&mut self, key: K, value: Arc<V>) -> Option<Arc<V>> {
        let Some(root) = self.root.as_mut() else {
            self.root = Some(Arc::new(Node::Leaf { keys: vec![key], values: vec![value] }));
            self.len = 1;
            return None;
        };
        let (replaced, split) = insert_node(root, key, value);
        if let Some((sep, right)) = split
            && let Some(left) = self.root.take()
        {
            self.root = Some(Arc::new(Node::Internal { keys: vec![sep], children: vec![left, right] }));
        }
        if replaced.is_none() {
            self.len = self.len.saturating_add(1);
        }
        replaced
    }

    /// Removes `key`, returning its `Arc<V>` if present. Does not copy any nodes on a miss.
    pub fn remove_arc<Q>(&mut self, key: &Q) -> Option<Arc<V>>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        if !self.contains_key(key) {
            return None;
        }
        let root = self.root.as_mut()?;
        let removed = remove_node(root, key)?;
        self.len = self.len.saturating_sub(1);
        let collapse = match root.as_ref() {
            Node::Leaf { keys, .. } if keys.is_empty() => Some(None),
            Node::Internal { keys, children } if keys.is_empty() => Some(children.first().map(Arc::clone)),
            _ => None,
        };
        if let Some(next_root) = collapse {
            self.root = next_root;
        }
        Some(removed)
    }
}

impl<K: Ord + Clone, V: Clone> CowMap<K, V> {
    /// Returns a mutable reference to the value for `key`, path-copying only nodes along the
    /// search path and calling `Arc::make_mut` on the single touched value. Does not copy any
    /// nodes when `key` is absent.
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        if !self.contains_key(key) {
            return None;
        }
        let mut cur = self.root.as_mut()?;
        loop {
            match Arc::make_mut(cur) {
                Node::Internal { keys, children } => {
                    let idx = child_index(keys, key);
                    cur = children.get_mut(idx)?;
                }
                Node::Leaf { keys, values } => {
                    let idx = keys.binary_search_by(|k| k.borrow().cmp(key)).ok()?;
                    let slot = values.get_mut(idx)?;
                    return Some(Arc::make_mut(slot));
                }
            }
        }
    }

    /// Inserts `(key, value)`, returning the previous value if `key` was already present.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.insert_arc(key, Arc::new(value)).map(Arc::unwrap_or_clone)
    }

    /// Removes `key`, returning its value if present.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.remove_arc(key).map(Arc::unwrap_or_clone)
    }

    /// Materializes an owned `BTreeMap<K, V>` snapshot (e.g. for `WorldCheckpoint`).
    pub fn to_btree_map(&self) -> BTreeMap<K, V> {
        self.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

impl<K: Clone, V: Clone> CowMap<K, V> {
    /// Returns a lazy copy-on-write mutable iterator over `(&K, &mut V)` in strictly ascending
    /// key order. Nodes and values are cloned via `Arc::make_mut` only as visited, keeping
    /// unvisited subtrees and entries structurally shared with existing clones.
    pub fn iter_mut(&mut self) -> IterMut<'_, K, V> {
        IterMut::new(self)
    }

    /// Returns a lazy copy-on-write mutable iterator over `&mut V` in strictly ascending key order.
    pub fn values_mut(&mut self) -> ValuesMut<'_, K, V> {
        ValuesMut(self.iter_mut())
    }
}

type SplitResult<K, V> = Option<(K, Arc<Node<K, V>>)>;

fn insert_node<K: Ord + Clone, V>(node: &mut Arc<Node<K, V>>, key: K, value: Arc<V>) -> (Option<Arc<V>>, SplitResult<K, V>) {
    match Arc::make_mut(node) {
        Node::Leaf { keys, values } => match keys.binary_search(&key) {
            Ok(idx) => {
                let prev = values.get_mut(idx).map(|slot| std::mem::replace(slot, value));
                (prev, None)
            }
            Err(idx) => {
                keys.insert(idx, key);
                values.insert(idx, value);
                if keys.len() <= MAX_KEYS {
                    return (None, None);
                }
                let mid = keys.len() / 2;
                let right_keys = keys.split_off(mid);
                let right_values = values.split_off(mid);
                let split = right_keys.first().cloned().map(|sep| (sep, Arc::new(Node::Leaf { keys: right_keys, values: right_values })));
                (None, split)
            }
        },
        Node::Internal { keys, children } => {
            let idx = child_index(keys, &key);
            let Some(child) = children.get_mut(idx) else {
                return (None, None);
            };
            let (replaced, child_split) = insert_node(child, key, value);
            let Some((sep, right_child)) = child_split else {
                return (replaced, None);
            };
            keys.insert(idx, sep);
            children.insert(idx + 1, right_child);
            if keys.len() <= MAX_KEYS {
                return (replaced, None);
            }
            let mid = keys.len() / 2;
            let mut right_keys = keys.split_off(mid);
            let split = if mid < children.len() && !right_keys.is_empty() {
                let right_children = children.split_off(mid + 1);
                let promoted = right_keys.remove(0);
                Some((promoted, Arc::new(Node::Internal { keys: right_keys, children: right_children })))
            } else {
                None
            };
            (replaced, split)
        }
    }
}

fn remove_node<K, Q, V>(node: &mut Arc<Node<K, V>>, key: &Q) -> Option<Arc<V>>
where
    K: Borrow<Q> + Ord + Clone,
    Q: Ord + ?Sized,
{
    match Arc::make_mut(node) {
        Node::Leaf { keys, values } => {
            let idx = keys.binary_search_by(|k| k.borrow().cmp(key)).ok()?;
            keys.remove(idx);
            if idx < values.len() { Some(values.remove(idx)) } else { None }
        }
        Node::Internal { keys, children } => {
            let idx = child_index(keys, key);
            let removed = remove_node(children.get_mut(idx)?, key)?;
            if children.get(idx).is_some_and(|c| c.key_len() < MIN_KEYS) {
                rebalance_child(keys, children, idx);
            }
            Some(removed)
        }
    }
}

fn rebalance_child<K: Clone, V>(keys: &mut Vec<K>, children: &mut Vec<Arc<Node<K, V>>>, idx: usize) {
    if idx > 0 && children.get(idx - 1).is_some_and(|left| left.key_len() > MIN_KEYS) {
        borrow_from_left(keys, children, idx);
        return;
    }
    if idx + 1 < children.len() && children.get(idx + 1).is_some_and(|right| right.key_len() > MIN_KEYS) {
        borrow_from_right(keys, children, idx);
        return;
    }
    let merge_left = if idx > 0 { idx - 1 } else { idx };
    merge_children(keys, children, merge_left);
}

fn borrow_from_left<K: Clone, V>(keys: &mut [K], children: &mut [Arc<Node<K, V>>], idx: usize) {
    if idx == 0 || idx >= children.len() {
        return;
    }
    let Some(parent_key) = keys.get_mut(idx - 1) else {
        return;
    };
    let (left_half, right_half) = children.split_at_mut(idx);
    let (Some(left_arc), Some(right_arc)) = (left_half.last_mut(), right_half.first_mut()) else {
        return;
    };
    match (Arc::make_mut(left_arc), Arc::make_mut(right_arc)) {
        (Node::Leaf { keys: lk, values: lv }, Node::Leaf { keys: rk, values: rv }) => {
            if let (Some(k), Some(v)) = (lk.pop(), lv.pop()) {
                *parent_key = k.clone();
                rk.insert(0, k);
                rv.insert(0, v);
            }
        }
        (Node::Internal { keys: lk, children: lc }, Node::Internal { keys: rk, children: rc }) => {
            if let (Some(k), Some(c)) = (lk.pop(), lc.pop()) {
                let old_sep = std::mem::replace(parent_key, k);
                rk.insert(0, old_sep);
                rc.insert(0, c);
            }
        }
        _ => {}
    }
}

fn borrow_from_right<K: Clone, V>(keys: &mut [K], children: &mut [Arc<Node<K, V>>], idx: usize) {
    if idx + 1 >= children.len() {
        return;
    }
    let Some(parent_key) = keys.get_mut(idx) else {
        return;
    };
    let (left_half, right_half) = children.split_at_mut(idx + 1);
    let (Some(left_arc), Some(right_arc)) = (left_half.last_mut(), right_half.first_mut()) else {
        return;
    };
    match (Arc::make_mut(left_arc), Arc::make_mut(right_arc)) {
        (Node::Leaf { keys: lk, values: lv }, Node::Leaf { keys: rk, values: rv }) if !rk.is_empty() && !rv.is_empty() => {
            let k = rk.remove(0);
            let v = rv.remove(0);
            lk.push(k);
            lv.push(v);
            if let Some(new_sep) = rk.first().cloned() {
                *parent_key = new_sep;
            }
        }
        (Node::Internal { keys: lk, children: lc }, Node::Internal { keys: rk, children: rc }) if !rk.is_empty() && !rc.is_empty() => {
            let k = rk.remove(0);
            let c = rc.remove(0);
            let old_sep = std::mem::replace(parent_key, k);
            lk.push(old_sep);
            lc.push(c);
        }
        _ => {}
    }
}

fn merge_children<K: Clone, V>(keys: &mut Vec<K>, children: &mut Vec<Arc<Node<K, V>>>, merge_left: usize) {
    if merge_left >= keys.len() || merge_left + 1 >= children.len() {
        return;
    }
    let sep = keys.remove(merge_left);
    let right_arc = children.remove(merge_left + 1);
    let right_node = Arc::try_unwrap(right_arc).unwrap_or_else(|arc| (*arc).clone());
    let Some(left_arc) = children.get_mut(merge_left) else {
        return;
    };
    match (Arc::make_mut(left_arc), right_node) {
        (Node::Leaf { keys: lk, values: lv }, Node::Leaf { keys: rk, values: rv }) => {
            lk.extend(rk);
            lv.extend(rv);
        }
        (Node::Internal { keys: lk, children: lc }, Node::Internal { keys: rk, children: rc }) => {
            lk.push(sep);
            lk.extend(rk);
            lc.extend(rc);
        }
        _ => {}
    }
}

impl<K, Q, V> Index<&Q> for CowMap<K, V>
where
    K: Borrow<Q> + Ord,
    Q: Ord + ?Sized,
{
    type Output = V;

    fn index(&self, key: &Q) -> &Self::Output {
        if let Some(value) = self.get(key) {
            return value;
        }
        let empty: &[V] = &[];
        let missing = self.len.wrapping_add(1);
        &empty[missing]
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for CowMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

impl<K: Eq, V: Eq> Eq for CowMap<K, V> {}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for CowMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Ord + Clone, V> From<BTreeMap<K, V>> for CowMap<K, V> {
    fn from(map: BTreeMap<K, V>) -> Self {
        Self::from_btree_map(map)
    }
}

impl<K: Ord + Clone, V> FromIterator<(K, V)> for CowMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut map = Self::new();
        for (k, v) in iter {
            map.insert_arc(k, Arc::new(v));
        }
        map
    }
}

impl<K: Ord + Clone, V> Extend<(K, V)> for CowMap<K, V> {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, iter: I) {
        for (k, v) in iter {
            self.insert_arc(k, Arc::new(v));
        }
    }
}

impl<K: Serialize, V: Serialize> Serialize for CowMap<K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.len))?;
        for (k, v) in self.iter() {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de, K, V> Deserialize<'de> for CowMap<K, V>
where
    K: Deserialize<'de> + Ord + Clone,
    V: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct CowMapVisitor<K, V>(PhantomData<(K, V)>);
        impl<'de, K, V> Visitor<'de> for CowMapVisitor<K, V>
        where
            K: Deserialize<'de> + Ord + Clone,
            V: Deserialize<'de>,
        {
            type Value = CowMap<K, V>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> std::result::Result<Self::Value, A::Error> {
                let mut map = CowMap::new();
                while let Some((k, v)) = access.next_entry()? {
                    map.insert_arc(k, Arc::new(v));
                }
                Ok(map)
            }
        }
        deserializer.deserialize_map(CowMapVisitor(PhantomData))
    }
}

type ChildStack<'a, K, V> = Vec<(&'a [Arc<Node<K, V>>], usize)>;

/// Borrowing iterator over `(&K, &Arc<V>)` entries of a [`CowMap`] in sorted order.
pub struct IterArc<'a, K, V> {
    stack: ChildStack<'a, K, V>,
    leaf_keys: &'a [K],
    leaf_values: &'a [Arc<V>],
    leaf_idx: usize,
    remaining: usize,
}

impl<K, V> Clone for IterArc<'_, K, V> {
    fn clone(&self) -> Self {
        Self { stack: self.stack.clone(), leaf_keys: self.leaf_keys, leaf_values: self.leaf_values, leaf_idx: self.leaf_idx, remaining: self.remaining }
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for IterArc<'_, K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}

impl<'a, K, V> IterArc<'a, K, V> {
    fn new(map: &'a CowMap<K, V>) -> Self {
        let mut iter = Self { stack: Vec::new(), leaf_keys: &[], leaf_values: &[], leaf_idx: 0, remaining: map.len };
        if let Some(root) = &map.root {
            iter.descend_left(root.as_ref());
        }
        iter
    }

    fn descend_left(&mut self, mut node: &'a Node<K, V>) {
        loop {
            match node {
                Node::Leaf { keys, values } => {
                    self.leaf_keys = keys;
                    self.leaf_values = values;
                    self.leaf_idx = 0;
                    return;
                }
                Node::Internal { children, .. } => {
                    let Some(first) = children.first() else {
                        return;
                    };
                    if children.len() > 1 {
                        self.stack.push((children, 1));
                    }
                    node = first.as_ref();
                }
            }
        }
    }
}

impl<'a, K, V> Iterator for IterArc<'a, K, V> {
    type Item = (&'a K, &'a Arc<V>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let (Some(k), Some(v)) = (self.leaf_keys.get(self.leaf_idx), self.leaf_values.get(self.leaf_idx)) {
                self.leaf_idx = self.leaf_idx.saturating_add(1);
                self.remaining = self.remaining.saturating_sub(1);
                return Some((k, v));
            }
            let Some((children, next_idx)) = self.stack.pop() else {
                self.remaining = 0;
                return None;
            };
            let Some(child) = children.get(next_idx) else {
                continue;
            };
            let after = next_idx.saturating_add(1);
            if after < children.len() {
                self.stack.push((children, after));
            }
            self.descend_left(child.as_ref());
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for IterArc<'_, K, V> {
    fn len(&self) -> usize {
        self.remaining
    }
}

impl<K, V> FusedIterator for IterArc<'_, K, V> {}

/// Borrowing iterator over `(&K, &V)` entries of a [`CowMap`] in sorted order.
pub struct Iter<'a, K, V>(IterArc<'a, K, V>);

impl<K, V> Clone for Iter<'_, K, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for Iter<'_, K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (k, v.as_ref()))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<K, V> ExactSizeIterator for Iter<'_, K, V> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl<K, V> FusedIterator for Iter<'_, K, V> {}

/// Borrowing iterator over `(&K, &V)` entries within a key range of a [`CowMap`] in sorted order.
pub struct Range<'a, K, V> {
    stack: ChildStack<'a, K, V>,
    leaf_keys: &'a [K],
    leaf_values: &'a [Arc<V>],
    leaf_idx: usize,
    end_key: Option<&'a K>,
    done: bool,
}

impl<K, V> Clone for Range<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            stack: self.stack.clone(),
            leaf_keys: self.leaf_keys,
            leaf_values: self.leaf_values,
            leaf_idx: self.leaf_idx,
            end_key: self.end_key,
            done: self.done,
        }
    }
}

impl<'a, K: Ord, V> Range<'a, K, V> {
    fn empty() -> Self {
        Self { stack: Vec::new(), leaf_keys: &[], leaf_values: &[], leaf_idx: 0, end_key: None, done: true }
    }

    fn new<Q, R>(map: &'a CowMap<K, V>, range: R) -> Self
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
        R: RangeBounds<Q>,
    {
        let Some(root) = &map.root else {
            return Self::empty();
        };
        let end_key = match range.end_bound() {
            Bound::Unbounded => None,
            Bound::Included(hi) => match find_last_matching(root.as_ref(), hi, true) {
                Some(k) => Some(k),
                None => return Self::empty(),
            },
            Bound::Excluded(hi) => match find_last_matching(root.as_ref(), hi, false) {
                Some(k) => Some(k),
                None => return Self::empty(),
            },
        };
        let mut iter = Self { stack: Vec::new(), leaf_keys: &[], leaf_values: &[], leaf_idx: 0, end_key, done: false };
        match range.start_bound() {
            Bound::Unbounded => iter.descend_left(root.as_ref()),
            Bound::Included(lo) => iter.seek_start(root.as_ref(), lo, true),
            Bound::Excluded(lo) => iter.seek_start(root.as_ref(), lo, false),
        }
        iter
    }

    fn descend_left(&mut self, mut node: &'a Node<K, V>) {
        loop {
            match node {
                Node::Leaf { keys, values } => {
                    self.leaf_keys = keys;
                    self.leaf_values = values;
                    self.leaf_idx = 0;
                    return;
                }
                Node::Internal { children, .. } => {
                    let Some(first) = children.first() else {
                        return;
                    };
                    if children.len() > 1 {
                        self.stack.push((children, 1));
                    }
                    node = first.as_ref();
                }
            }
        }
    }

    fn seek_start<Q>(&mut self, mut node: &'a Node<K, V>, lo: &Q, inclusive: bool)
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        loop {
            match node {
                Node::Leaf { keys, values } => {
                    let pos = match keys.binary_search_by(|k| k.borrow().cmp(lo)) {
                        Ok(i) if inclusive => i,
                        Ok(i) => i.saturating_add(1),
                        Err(i) => i,
                    };
                    self.leaf_keys = keys;
                    self.leaf_values = values;
                    self.leaf_idx = pos;
                    return;
                }
                Node::Internal { keys, children } => {
                    let idx = child_index(keys, lo);
                    let Some(child) = children.get(idx) else {
                        return;
                    };
                    let after = idx.saturating_add(1);
                    if after < children.len() {
                        self.stack.push((children, after));
                    }
                    node = child.as_ref();
                }
            }
        }
    }
}

impl<'a, K: Ord, V> Iterator for Range<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            if let (Some(k), Some(v)) = (self.leaf_keys.get(self.leaf_idx), self.leaf_values.get(self.leaf_idx)) {
                if self.end_key.is_some_and(|end| k > end) {
                    self.done = true;
                    return None;
                }
                self.leaf_idx = self.leaf_idx.saturating_add(1);
                return Some((k, v.as_ref()));
            }
            let Some((children, next_idx)) = self.stack.pop() else {
                self.done = true;
                return None;
            };
            let Some(child) = children.get(next_idx) else {
                continue;
            };
            let after = next_idx.saturating_add(1);
            if after < children.len() {
                self.stack.push((children, after));
            }
            self.descend_left(child.as_ref());
        }
    }
}

impl<K: Ord, V> FusedIterator for Range<'_, K, V> {}

fn last_key_in_node<K, V>(mut node: &Node<K, V>) -> Option<&K> {
    loop {
        match node {
            Node::Leaf { keys, .. } => return keys.last(),
            Node::Internal { children, .. } => node = children.last()?.as_ref(),
        }
    }
}

fn find_last_matching<'a, K, Q, V>(node: &'a Node<K, V>, hi: &Q, inclusive: bool) -> Option<&'a K>
where
    K: Borrow<Q> + Ord,
    Q: Ord + ?Sized,
{
    match node {
        Node::Leaf { keys, .. } => {
            let pos = match keys.binary_search_by(|k| k.borrow().cmp(hi)) {
                Ok(i) => {
                    if inclusive {
                        Some(i)
                    } else {
                        i.checked_sub(1)
                    }
                }
                Err(i) => i.checked_sub(1),
            }?;
            keys.get(pos)
        }
        Node::Internal { keys, children } => {
            let idx = child_index(keys, hi);
            if let Some(child) = children.get(idx)
                && let Some(found) = find_last_matching(child.as_ref(), hi, inclusive)
            {
                return Some(found);
            }
            let prev_idx = idx.checked_sub(1)?;
            let prev_child = children.get(prev_idx)?;
            last_key_in_node(prev_child.as_ref())
        }
    }
}

/// Borrowing iterator over `&K` keys of a [`CowMap`] in sorted order.
pub struct Keys<'a, K, V>(IterArc<'a, K, V>);

impl<K, V> Clone for Keys<'_, K, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K: fmt::Debug, V> fmt::Debug for Keys<'_, K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}

impl<'a, K, V> Iterator for Keys<'a, K, V> {
    type Item = &'a K;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, _)| k)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<K, V> ExactSizeIterator for Keys<'_, K, V> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl<K, V> FusedIterator for Keys<'_, K, V> {}

/// Borrowing iterator over `&V` values of a [`CowMap`] in sorted key order.
pub struct Values<'a, K, V>(IterArc<'a, K, V>);

impl<K, V> Clone for Values<'_, K, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K, V: fmt::Debug> fmt::Debug for Values<'_, K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}

impl<'a, K, V> Iterator for Values<'a, K, V> {
    type Item = &'a V;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(_, v)| v.as_ref())
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<K, V> ExactSizeIterator for Values<'_, K, V> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl<K, V> FusedIterator for Values<'_, K, V> {}

impl<'a, K, V> IntoIterator for &'a CowMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

type LeafMutIter<'a, K, V> = std::iter::Zip<std::slice::Iter<'a, K>, std::slice::IterMut<'a, Arc<V>>>;

enum MutFrame<'a, K, V> {
    Internal(std::slice::IterMut<'a, Arc<Node<K, V>>>),
    Leaf(LeafMutIter<'a, K, V>),
}

/// Lazy copy-on-write mutable iterator over `(&K, &mut V)` entries of a [`CowMap`] in sorted order.
pub struct IterMut<'a, K, V> {
    stack: Vec<MutFrame<'a, K, V>>,
    remaining: usize,
}

impl<'a, K: Clone, V: Clone> IterMut<'a, K, V> {
    fn new(map: &'a mut CowMap<K, V>) -> Self {
        let mut iter = Self { stack: Vec::new(), remaining: map.len };
        if let Some(root) = map.root.as_mut() {
            iter.push_node(root);
        }
        iter
    }

    fn push_node(&mut self, mut node: &'a mut Arc<Node<K, V>>) {
        loop {
            match Arc::make_mut(node) {
                Node::Leaf { keys, values } => {
                    self.stack.push(MutFrame::Leaf(keys.iter().zip(values.iter_mut())));
                    return;
                }
                Node::Internal { children, .. } => {
                    let mut it = children.iter_mut();
                    let Some(first) = it.next() else {
                        return;
                    };
                    self.stack.push(MutFrame::Internal(it));
                    node = first;
                }
            }
        }
    }
}

impl<'a, K: Clone, V: Clone> Iterator for IterMut<'a, K, V> {
    type Item = (&'a K, &'a mut V);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.stack.last_mut()? {
                MutFrame::Leaf(leaf) => {
                    if let Some((k, v)) = leaf.next() {
                        self.remaining = self.remaining.saturating_sub(1);
                        return Some((k, Arc::make_mut(v)));
                    }
                    self.stack.pop();
                }
                MutFrame::Internal(children) => {
                    if let Some(child) = children.next() {
                        self.push_node(child);
                    } else {
                        self.stack.pop();
                    }
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K: Clone, V: Clone> ExactSizeIterator for IterMut<'_, K, V> {
    fn len(&self) -> usize {
        self.remaining
    }
}

impl<K: Clone, V: Clone> FusedIterator for IterMut<'_, K, V> {}

/// Lazy copy-on-write mutable iterator over `&mut V` values of a [`CowMap`] in sorted key order.
pub struct ValuesMut<'a, K, V>(IterMut<'a, K, V>);

impl<'a, K: Clone, V: Clone> Iterator for ValuesMut<'a, K, V> {
    type Item = &'a mut V;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(_, v)| v)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<K: Clone, V: Clone> ExactSizeIterator for ValuesMut<'_, K, V> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl<K: Clone, V: Clone> FusedIterator for ValuesMut<'_, K, V> {}

impl<'a, K: Clone, V: Clone> IntoIterator for &'a mut CowMap<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = IterMut<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

enum IntoFrame<K, V> {
    Internal(std::vec::IntoIter<Arc<Node<K, V>>>),
    Leaf(std::iter::Zip<std::vec::IntoIter<K>, std::vec::IntoIter<Arc<V>>>),
}

/// Owning iterator over `(K, V)` entries of a [`CowMap`] in sorted order.
pub struct IntoIter<K, V> {
    stack: Vec<IntoFrame<K, V>>,
    remaining: usize,
}

impl<K: Clone, V: Clone> IntoIter<K, V> {
    fn push_node(&mut self, node: Arc<Node<K, V>>) {
        let mut cur = node;
        loop {
            match Arc::unwrap_or_clone(cur) {
                Node::Leaf { keys, values } => {
                    self.stack.push(IntoFrame::Leaf(keys.into_iter().zip(values)));
                    return;
                }
                Node::Internal { children, .. } => {
                    let mut it = children.into_iter();
                    let Some(first) = it.next() else {
                        return;
                    };
                    self.stack.push(IntoFrame::Internal(it));
                    cur = first;
                }
            }
        }
    }
}

impl<K: Clone, V: Clone> Iterator for IntoIter<K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.stack.last_mut()? {
                IntoFrame::Leaf(leaf) => {
                    if let Some((k, v)) = leaf.next() {
                        self.remaining = self.remaining.saturating_sub(1);
                        return Some((k, Arc::unwrap_or_clone(v)));
                    }
                    self.stack.pop();
                }
                IntoFrame::Internal(children) => {
                    if let Some(child) = children.next() {
                        self.push_node(child);
                    } else {
                        self.stack.pop();
                    }
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K: Clone, V: Clone> ExactSizeIterator for IntoIter<K, V> {
    fn len(&self) -> usize {
        self.remaining
    }
}

impl<K: Clone, V: Clone> FusedIterator for IntoIter<K, V> {}

impl<K: Clone, V: Clone> IntoIterator for CowMap<K, V> {
    type Item = (K, V);
    type IntoIter = IntoIter<K, V>;

    fn into_iter(self) -> Self::IntoIter {
        let mut iter = IntoIter { stack: Vec::new(), remaining: self.len };
        if let Some(root) = self.root {
            iter.push_node(root);
        }
        iter
    }
}

#[cfg(test)]
mod tests {
    use super::{CowMap, MAX_KEYS, MIN_KEYS, Node};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn assert_invariants<K: Ord + std::fmt::Debug, V>(map: &CowMap<K, V>) -> usize {
        let Some(root) = &map.root else {
            assert_eq!(map.len, 0);
            return 0;
        };
        let (count, depth) = check_node(root.as_ref(), true, None, None);
        assert_eq!(count, map.len, "leaf entry count must match map.len");
        depth
    }

    fn check_node<'a, K: Ord + std::fmt::Debug, V>(node: &'a Node<K, V>, is_root: bool, min_incl: Option<&'a K>, max_excl: Option<&'a K>) -> (usize, usize) {
        match node {
            Node::Leaf { keys, values } => {
                assert_eq!(keys.len(), values.len());
                assert!(!keys.is_empty());
                assert!(keys.len() <= MAX_KEYS);
                if !is_root {
                    assert!(keys.len() >= MIN_KEYS, "leaf underflow: {} < {MIN_KEYS}", keys.len());
                }
                for pair in keys.windows(2) {
                    assert!(pair[0] < pair[1], "leaf keys not strictly sorted");
                }
                if let Some(lo) = min_incl {
                    assert!(keys[0] >= *lo, "leaf key {:?} < min_incl {:?}", keys[0], lo);
                }
                if let Some(hi) = max_excl {
                    assert!(*keys.last().unwrap() < *hi, "leaf key {:?} >= max_excl {:?}", keys.last(), hi);
                }
                (keys.len(), 1)
            }
            Node::Internal { keys, children } => {
                assert_eq!(children.len(), keys.len() + 1);
                assert!(!keys.is_empty());
                assert!(keys.len() <= MAX_KEYS);
                if !is_root {
                    assert!(keys.len() >= MIN_KEYS, "internal underflow: {} < {MIN_KEYS}", keys.len());
                }
                for pair in keys.windows(2) {
                    assert!(pair[0] < pair[1], "internal separator keys not strictly sorted");
                }
                let mut total = 0;
                let mut expected_depth = None;
                for (i, child) in children.iter().enumerate() {
                    let child_min = if i == 0 { min_incl } else { Some(&keys[i - 1]) };
                    let child_max = if i < keys.len() { Some(&keys[i]) } else { max_excl };
                    let (sub_count, sub_depth) = check_node(child.as_ref(), false, child_min, child_max);
                    if let Some(d) = expected_depth {
                        assert_eq!(sub_depth, d, "unbalanced B-tree leaf depth");
                    } else {
                        expected_depth = Some(sub_depth);
                    }
                    total += sub_count;
                }
                (total, expected_depth.unwrap() + 1)
            }
        }
    }

    #[test]
    fn btree_invariants_across_splits_borrows_and_merges() {
        let mut cow = CowMap::new();
        let mut ref_map = BTreeMap::new();
        let mut state: u64 = 0x517c_c1b7_2722_0a95;
        let mut next_rand = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 32) as u32
        };

        // Insert 2,000 pseudorandom keys, checking invariants periodically.
        for i in 0..2000u32 {
            let k = next_rand() % 1500;
            let v = format!("v-{i}-{k}");
            assert_eq!(cow.insert(k, v.clone()), ref_map.insert(k, v));
            if i % 25 == 0 {
                assert_invariants(&cow);
            }
        }
        let depth = assert_invariants(&cow);
        assert!(depth <= 3, "2000-entry B=16 tree depth should be <= 3, got {depth}");

        // Snapshot before deletes to verify structural sharing + persistence.
        let snapshot = cow.clone();
        let snapshot_ref = ref_map.clone();
        assert!(cow.root_ptr_eq(&snapshot));

        // Mutate via get_mut and delete half the keys, triggering borrows & merges.
        for i in 0..1500u32 {
            if i % 3 == 0 {
                if let Some(val) = cow.get_mut(&i) {
                    val.push_str("-mut");
                }
                if let Some(val) = ref_map.get_mut(&i) {
                    val.push_str("-mut");
                }
            } else {
                assert_eq!(cow.remove(&i), ref_map.remove(&i));
            }
            if i % 20 == 0 {
                assert_invariants(&cow);
            }
        }
        assert_invariants(&cow);
        assert_eq!(cow.iter().map(|(&k, v)| (k, v.clone())).collect::<BTreeMap<_, _>>(), ref_map);

        // Snapshot must remain completely intact and unchanged.
        assert_invariants(&snapshot);
        assert_eq!(snapshot.iter().map(|(&k, v)| (k, v.clone())).collect::<BTreeMap<_, _>>(), snapshot_ref);

        // Drain all remaining keys down to empty.
        let remaining_keys: Vec<u32> = cow.keys().copied().collect();
        for k in remaining_keys {
            assert!(cow.remove(&k).is_some());
            assert_invariants(&cow);
        }
        assert!(cow.is_empty());
        assert_eq!(cow.len(), 0);
    }

    #[test]
    fn depth_at_65536_keys_is_at_most_four() {
        let mut map = CowMap::new();
        for i in 0..65_536u32 {
            map.insert_arc(i, Arc::new(i));
        }
        let depth = assert_invariants(&map);
        assert!(depth <= 4, "65,536-entry B=16 tree depth must be <= 4, got {depth}");
        let cloned = map.clone();
        assert!(map.root_ptr_eq(&cloned));
        let untouched = map.get_arc(&100).unwrap().clone();
        *map.get_mut(&50_000).unwrap() = 999_999;
        assert!(!map.root_ptr_eq(&cloned));
        assert!(Arc::ptr_eq(map.get_arc(&100).unwrap(), &untouched));
        assert_eq!(cloned.get(&50_000), Some(&50_000));
        assert_eq!(map.get(&50_000), Some(&999_999));
    }
}
