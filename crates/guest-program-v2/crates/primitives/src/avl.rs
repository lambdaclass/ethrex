//! The hash table's overflow map: an AVL tree of entry indexes whose nodes live in [`Chunks`],
//! linked by index.
//!
//! A key lands here only when a prover chose keys that fill its probe window, so the map must
//! stay O(log n) whatever the keys: the AVL rules keep every path within 1.44 log2(n) nodes.
//! A node holds the index of its entry in the table's dense entries, never the entry, and the
//! tree is ordered by those entries' keys, which the caller compares. Nodes are never removed
//! one by one; the map is emptied whole, and the chunks keep their nodes' memory for the next
//! keys. ZisK's allocator never frees, so a map that freed its nodes on each clear (a
//! `BTreeMap`) would spend new memory for every transaction's transient storage, and the table's
//! growth, which empties the map and fills it again, would spend it at every doubling.
//! Insertion walks down and back up with an explicit path, never recursing.

use core::cmp::Ordering;

use crate::chunks::Chunks;

const NIL: u32 = u32::MAX;

/// Deeper than any AVL tree of fewer than `u32::MAX` nodes (1.44 log2(2^32) is about 46).
const MAX_HEIGHT: usize = 64;

struct Node {
    /// The entry's index in the table's dense entries.
    entry: u32,
    left: u32,
    right: u32,
    height: u8,
}

pub(crate) struct Avl {
    nodes: Chunks<Node>,
    root: u32,
}

impl Avl {
    pub(crate) const fn new() -> Self {
        Self {
            nodes: Chunks::new(),
            root: NIL,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Empties the map, keeping its nodes' memory.
    pub(crate) fn clear(&mut self) {
        self.nodes.clear();
        self.root = NIL;
    }

    /// The entry whose key `order` matches: `order(entry)` compares the key looked for with
    /// `entry`'s.
    pub(crate) fn find(&self, order: impl Fn(u32) -> Ordering) -> Option<u32> {
        let mut at = self.root;
        while let Some(node) = self.nodes.get(at) {
            match order(node.entry) {
                Ordering::Less => at = node.left,
                Ordering::Greater => at = node.right,
                Ordering::Equal => return Some(node.entry),
            }
        }
        None
    }

    /// Adds `entry`, whose key `order` compares with other entries' as in [`Avl::find`], and
    /// returns whether it was added: not when its key is here already, or past `u32::MAX - 1`
    /// nodes, which need hundreds of gigabytes, so the heap runs out first and no input gets
    /// there.
    pub(crate) fn insert(&mut self, entry: u32, order: impl Fn(u32) -> Ordering) -> bool {
        let mut path = [NIL; MAX_HEIGHT];
        let mut went_left = [false; MAX_HEIGHT];
        let mut depth = 0;
        let mut at = self.root;
        while let Some(node) = self.nodes.get(at) {
            let left = match order(node.entry) {
                Ordering::Less => true,
                Ordering::Greater => false,
                Ordering::Equal => return false,
            };
            let next = if left { node.left } else { node.right };
            if let (Some(step), Some(side)) = (path.get_mut(depth), went_left.get_mut(depth)) {
                *step = at;
                *side = left;
            }
            depth += 1;
            at = next;
        }
        if depth > MAX_HEIGHT || self.nodes.len() >= NIL as usize {
            return false;
        }
        let Some(added) = self.nodes.push(Node {
            entry,
            left: NIL,
            right: NIL,
            height: 1,
        }) else {
            return false;
        };
        // Back up the path: link each subtree's new root into its parent and rebalance.
        let mut child = added;
        while depth > 0 {
            depth -= 1;
            let (Some(&parent), Some(&left)) = (path.get(depth), went_left.get(depth)) else {
                break;
            };
            if let Some(node) = self.nodes.get_mut(parent) {
                if left {
                    node.left = child;
                } else {
                    node.right = child;
                }
            }
            child = self.balance(parent);
        }
        self.root = child;
        true
    }

    fn height(&self, at: u32) -> u8 {
        self.nodes.get(at).map_or(0, |node| node.height)
    }

    fn update(&mut self, at: u32) {
        let (left, right) = self.children(at);
        let height = self.height(left).max(self.height(right)) + 1;
        if let Some(node) = self.nodes.get_mut(at) {
            node.height = height;
        }
    }

    fn children(&self, at: u32) -> (u32, u32) {
        self.nodes
            .get(at)
            .map_or((NIL, NIL), |node| (node.left, node.right))
    }

    /// The left child of `at` becomes the subtree's root.
    fn rotate_right(&mut self, at: u32) -> u32 {
        let (left, _) = self.children(at);
        let (_, inner) = self.children(left);
        if let Some(node) = self.nodes.get_mut(at) {
            node.left = inner;
        }
        if let Some(node) = self.nodes.get_mut(left) {
            node.right = at;
        }
        self.update(at);
        self.update(left);
        left
    }

    /// The right child of `at` becomes the subtree's root.
    fn rotate_left(&mut self, at: u32) -> u32 {
        let (_, right) = self.children(at);
        let (inner, _) = self.children(right);
        if let Some(node) = self.nodes.get_mut(at) {
            node.right = inner;
        }
        if let Some(node) = self.nodes.get_mut(right) {
            node.left = at;
        }
        self.update(at);
        self.update(right);
        right
    }

    /// Restores the AVL rule at `at`, whose subtrees satisfy it; returns the subtree's root.
    fn balance(&mut self, at: u32) -> u32 {
        self.update(at);
        let (left, right) = self.children(at);
        let (left_height, right_height) = (self.height(left), self.height(right));
        if left_height > right_height + 1 {
            let (outer, inner) = self.children(left);
            if self.height(inner) > self.height(outer) {
                let rotated = self.rotate_left(left);
                if let Some(node) = self.nodes.get_mut(at) {
                    node.left = rotated;
                }
            }
            return self.rotate_right(at);
        }
        if right_height > left_height + 1 {
            let (inner, outer) = self.children(right);
            if self.height(inner) > self.height(outer) {
                let rotated = self.rotate_right(right);
                if let Some(node) = self.nodes.get_mut(at) {
                    node.right = rotated;
                }
            }
            return self.rotate_left(at);
        }
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;

    /// Every node's height is its subtree's, within one of its sibling's, and keys are in
    /// order; returns the subtree's height.
    fn check(map: &Avl, keys: &[u64], at: u32, low: Option<u64>, high: Option<u64>) -> u8 {
        let Some(node) = map.nodes.get(at) else {
            return 0;
        };
        let key = keys[node.entry as usize];
        assert!(low.is_none_or(|low| low < key));
        assert!(high.is_none_or(|high| key < high));
        let left = check(map, keys, node.left, low, Some(key));
        let right = check(map, keys, node.right, Some(key), high);
        assert!(left.abs_diff(right) <= 1);
        assert_eq!(node.height, left.max(right) + 1);
        node.height
    }

    /// The entry of `key` in `map`, whose entries' keys are `keys`.
    fn find(map: &Avl, keys: &[u64], key: u64) -> Option<u32> {
        map.find(|entry| key.cmp(&keys[entry as usize]))
    }

    #[test]
    fn the_tree_matches_an_ordered_map_and_stays_balanced() {
        let mut state = 1u64;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            state >> 40
        };
        let mut map = Avl::new();
        let mut reference = BTreeMap::new();
        for _ in 0..3 {
            // The table's dense entries: an entry is added for each new key.
            let mut keys: Vec<u64> = Vec::new();
            for step in 0..3_000u64 {
                // Ascending runs, the order that unbalances a plain tree, and random keys.
                let key = if step % 2 == 0 { step } else { next() % 5_000 };
                let present = find(&map, &keys, key);
                assert_eq!(present, reference.get(&key).copied());
                if present.is_none() {
                    keys.push(key);
                    let entry = keys.len() as u32 - 1;
                    assert!(map.insert(entry, |other| key.cmp(&keys[other as usize])));
                    reference.insert(key, entry);
                }
                // A key already here is refused.
                let entry = reference[&key];
                assert!(!map.insert(entry, |other| key.cmp(&keys[other as usize])));
            }
            check(&map, &keys, map.root, None, None);
            assert_eq!(map.len(), reference.len());
            // 1.44 log2(n) bounds an AVL tree's height.
            let bits = 64 - (map.len() as u64).leading_zeros();
            assert!(u32::from(map.height(map.root)) * 100 <= 145 * bits + 100);
            for key in 0..5_100 {
                assert_eq!(find(&map, &keys, key), reference.get(&key).copied());
            }
            map.clear();
            assert!(map.is_empty() && find(&map, &keys, 0).is_none());
            reference.clear();
        }
    }

    #[test]
    fn clearing_keeps_the_nodes_for_the_next_keys() {
        let keys: Vec<u32> = (0..1_000).collect();
        let mut map = Avl::new();
        for key in &keys {
            assert!(map.insert(*key, |other| key.cmp(&keys[other as usize])));
        }
        let chunks: Vec<*const Node> = (0..4)
            .map(|chunk| map.nodes.get(chunk * 256).unwrap() as *const Node)
            .collect();
        map.clear();
        assert!(map.is_empty() && find_u32(&map, &keys, 3).is_none());
        assert!(map.insert(7, |other| 7u32.cmp(&keys[other as usize])));
        assert_eq!(find_u32(&map, &keys, 7), Some(7));
        assert_eq!(map.len(), 1);
        // The same keys again land in the same nodes: nothing was allocated anew.
        map.clear();
        for key in &keys {
            assert!(map.insert(*key, |other| key.cmp(&keys[other as usize])));
        }
        let again: Vec<*const Node> = (0..4)
            .map(|chunk| map.nodes.get(chunk * 256).unwrap() as *const Node)
            .collect();
        assert_eq!(again, chunks);
        assert_eq!(find_u32(&map, &keys, 999), Some(999));
    }

    fn find_u32(map: &Avl, keys: &[u32], key: u32) -> Option<u32> {
        map.find(|entry| key.cmp(&keys[entry as usize]))
    }
}
