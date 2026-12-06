use alloc::sync::Arc;
#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};
use core::cmp::Ordering;

use crate::{
    PathRLP, Trie, TrieDB, TrieError, ValueRLP,
    error::InconsistentTreeError,
    nibbles::Nibbles,
    node::{Node, NodeRef},
    node_hash::NodeHash,
};

pub struct TrieIterator {
    db: Box<dyn TrieDB>,
    // The stack contains the current traversed path and the next node to be traversed.
    // It proactively stacks all children of a branch after consuming it to reduce accesses to the database.
    // The stack is really used as a convoluted FIFO, so elements are added in the reverse order they will be popped.
    // This avoids extra copies caused by taking elements from the front.
    stack: Vec<(Nibbles, NodeRef)>,
}

impl TrieIterator {
    pub(crate) fn new(trie: Trie) -> Self {
        let mut stack = Vec::new();
        if trie.root.is_valid() {
            stack.push((Nibbles::default(), trie.root));
        }
        Self { db: trie.db, stack }
    }

    /// Position the iterator to the first leaf >= key.
    /// Manually push the correct nodes to the stack so iteration doesn't rewind back
    /// to left children of a traversed branch node.
    pub fn advance(&mut self, key: PathRLP) -> Result<(), TrieError> {
        self.advance_inner(key, false)
    }

    /// Fallible equivalent of [`Self::advance`] that propagates backend read errors,
    /// hash mismatches, RLP decode failures, and missing child nodes instead of
    /// silently treating a failed node lookup as trie exhaustion.
    pub fn try_advance(&mut self, key: PathRLP) -> Result<(), TrieError> {
        self.advance_inner(key, true)
    }

    fn advance_inner(&mut self, key: PathRLP, strict: bool) -> Result<(), TrieError> {
        let Some((root_path, root_ref)) = self.stack.pop() else {
            return Ok(());
        };

        // Pushes the first nodes that are equal or greater than the prefixes
        // of the `key`, recursively, skipping non-leaf nodes and manually adding
        // right children of traversed branches.
        fn first_ge(
            db: &dyn TrieDB,
            prefix_nibbles: Nibbles,
            mut target_nibbles: Nibbles,
            node: NodeRef,
            new_stack: &mut Vec<(Nibbles, NodeRef)>,
            strict: bool,
        ) -> Result<(), TrieError> {
            let mut next_node = if strict {
                node.get_node_checked(db, prefix_nibbles.clone())?
                    .ok_or_else(|| {
                        let err = match node {
                            NodeRef::Hash(NodeHash::Hashed(hash)) => {
                                InconsistentTreeError::RootNotFound(hash)
                            }
                            _ => InconsistentTreeError::RootNotFoundNoHash,
                        };
                        TrieError::InconsistentTree(Box::new(err))
                    })?
            } else {
                let Some(n) = node
                    .get_node_checked(db, prefix_nibbles.clone())
                    .ok()
                    .flatten()
                else {
                    return Ok(());
                };
                n
            };
            match Arc::make_mut(&mut next_node) {
                Node::Branch(branch_node) => {
                    // Add all children to the stack (in reverse order so we process first child frist)
                    let Some(choice) = target_nibbles.next_choice() else {
                        return Ok(());
                    };
                    let child = &branch_node.choices[choice];
                    // If a prefix of `key` exists under this branch, we recur to the child node, skipping
                    // the branch itself to avoid iterating lesser keys.
                    if child.is_valid() {
                        first_ge(
                            db,
                            prefix_nibbles.append_new(choice as u8),
                            target_nibbles,
                            child.clone(),
                            new_stack,
                            strict,
                        )?;
                    }
                    // Because we can't add the branch, we need to add the valid greater children.
                    for (offset, child) in branch_node.choices[choice + 1..16].iter().enumerate() {
                        let i = choice + 1 + offset;
                        if child.is_valid() {
                            new_stack.push((prefix_nibbles.append_new(i as u8), child.clone()));
                        }
                    }
                    Ok(())
                }
                Node::Extension(extension_node) => {
                    // Update path
                    let prefix = &extension_node.prefix;
                    match target_nibbles.compare_prefix(prefix) {
                        Ordering::Greater => Ok(()), // Path is lesser than `key`
                        Ordering::Less => {
                            // Path is greater than `key`, we need to iterate its child
                            let mut new_stacked = prefix_nibbles;
                            new_stacked.extend(&extension_node.prefix);
                            new_stack.push((new_stacked, extension_node.child.clone()));
                            Ok(())
                        }
                        Ordering::Equal => {
                            // This is a prefix of `key`, we'll need to check the child,
                            // but not iterate the node itself again.
                            target_nibbles = target_nibbles.offset(prefix.len());
                            let mut new_stacked = prefix_nibbles;
                            new_stacked.extend(&extension_node.prefix);
                            first_ge(
                                db,
                                new_stacked,
                                target_nibbles.clone(),
                                extension_node.child.clone(),
                                new_stack,
                                strict,
                            )
                        }
                    }
                }
                Node::Leaf(leaf) => {
                    let prefix = &leaf.partial;
                    match target_nibbles.compare_prefix(prefix) {
                        Ordering::Greater => Ok(()), // Leaf is less than `key`, ignore it
                        _ => {
                            // Leaf is greater than or equal to `key`, so it's in range for
                            // iteration.
                            new_stack.push((prefix_nibbles, node));
                            Ok(())
                        }
                    }
                }
            }
        }

        // Fetch the last node in the stack
        let target_nibbles = Nibbles::from_bytes(&key);
        first_ge(
            self.db.as_ref(),
            root_path,
            target_nibbles,
            root_ref,
            &mut self.stack,
            strict,
        )?;
        // We add nodes before recursing, so they're backwards.
        self.stack.reverse();
        Ok(())
    }
}

impl Iterator for TrieIterator {
    type Item = (Nibbles, Node);

    fn next(&mut self) -> Option<Self::Item> {
        if self.stack.is_empty() {
            return None;
        };
        // Fetch the last node in the stack
        let (mut path, next_node_ref) = self.stack.pop()?;
        let next_node = next_node_ref
            .get_node_checked(self.db.as_ref(), path.clone())
            .ok()
            .flatten()?;
        match &(*next_node) {
            Node::Branch(branch_node) => {
                // Add all children to the stack (in reverse order so we process first child frist)
                for (choice, child) in branch_node.choices.iter().enumerate().rev() {
                    if child.is_valid() {
                        let mut child_path = path.clone();
                        child_path.append(choice as u8);
                        self.stack.push((child_path, child.clone()))
                    }
                }
            }
            Node::Extension(extension_node) => {
                // Update path
                path.extend(&extension_node.prefix);
                // Add child to the stack
                self.stack
                    .push((path.clone(), extension_node.child.clone()));
            }
            Node::Leaf(leaf) => {
                path.extend(&leaf.partial);
            }
        }
        Some((path, (*next_node).clone()))
    }
}

impl TrieIterator {
    /// Fallible equivalent of [`Iterator::next`] that propagates backend read errors,
    /// hash mismatches, RLP decode failures, and missing child nodes instead of
    /// silently terminating iteration.
    pub fn try_next(&mut self) -> Result<Option<(Nibbles, Node)>, TrieError> {
        let Some((mut path, next_node_ref)) = self.stack.pop() else {
            return Ok(None);
        };
        let next_node = next_node_ref
            .get_node_checked(self.db.as_ref(), path.clone())?
            .ok_or_else(|| {
                let err = match next_node_ref {
                    NodeRef::Hash(NodeHash::Hashed(hash)) => {
                        InconsistentTreeError::RootNotFound(hash)
                    }
                    _ => InconsistentTreeError::RootNotFoundNoHash,
                };
                TrieError::InconsistentTree(Box::new(err))
            })?;
        match &(*next_node) {
            Node::Branch(branch_node) => {
                // Add all children to the stack in reverse order so we process the first child first.
                for (choice, child) in branch_node.choices.iter().enumerate().rev() {
                    if child.is_valid() {
                        let mut child_path = path.clone();
                        child_path.append(u8::try_from(choice).unwrap_or(0));
                        self.stack.push((child_path, child.clone()));
                    }
                }
            }
            Node::Extension(extension_node) => {
                path.extend(&extension_node.prefix);
                self.stack
                    .push((path.clone(), extension_node.child.clone()));
            }
            Node::Leaf(leaf) => {
                path.extend(&leaf.partial);
            }
        }
        Ok(Some((path, (*next_node).clone())))
    }

    /// Collects every value-bearing path in the trie, returning an error if any trie
    /// node is missing, corrupted, or fails to read from the backend.
    pub fn try_collect_content_paths(mut self) -> Result<Vec<PathRLP>, TrieError> {
        let mut paths = Vec::new();
        while let Some((path, node)) = self.try_next()? {
            match node {
                Node::Branch(branch_node) => {
                    if !branch_node.value.is_empty() {
                        paths.push(path.to_bytes());
                    }
                }
                Node::Extension(_) => {}
                Node::Leaf(_) => paths.push(path.to_bytes()),
            }
        }
        Ok(paths)
    }

    // TODO: construct path from nibbles
    pub fn content(self) -> impl Iterator<Item = (PathRLP, ValueRLP)> {
        self.filter_map(|(p, n)| match n {
            Node::Branch(branch_node) => {
                (!branch_node.value.is_empty()).then_some((p.to_bytes(), branch_node.value))
            }
            Node::Extension(_) => None,
            Node::Leaf(leaf_node) => Some((p.to_bytes(), leaf_node.value)),
        })
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::InMemoryTrieDB;
    use ethrex_crypto::NativeCrypto;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    #[test]
    fn try_collect_content_paths_errors_on_missing_child_node() {
        let map = Arc::new(Mutex::new(BTreeMap::new()));
        let mut trie = Trie::new(Box::new(InMemoryTrieDB::new(map.clone())));
        let k1 = vec![0x01; 32];
        let k2 = vec![0x11; 32];
        trie.insert(k1.clone(), vec![1; 40]).unwrap();
        trie.insert(k2.clone(), vec![2; 40]).unwrap();
        trie.commit(&NativeCrypto).unwrap();
        let root = trie.hash_no_commit(&NativeCrypto);

        // Complete trie succeeds and yields both keys.
        let opened = Trie::open(Box::new(InMemoryTrieDB::new(map.clone())), root);
        let paths = opened.into_iter().try_collect_content_paths().unwrap();
        assert_eq!(paths.len(), 2);

        // Remove one non-root internal/leaf node from the DB: fallible traversal must error
        // rather than silently returning a partial key list.
        {
            let mut db = map.lock().unwrap();
            let non_root_key = db
                .keys()
                .find(|k| !k.is_empty())
                .cloned()
                .expect("branch child node present");
            db.remove(&non_root_key);
        }
        let broken = Trie::open(Box::new(InMemoryTrieDB::new(map)), root);
        assert!(
            broken.into_iter().try_collect_content_paths().is_err(),
            "missing child node must fail fallible trie traversal"
        );
    }
}
