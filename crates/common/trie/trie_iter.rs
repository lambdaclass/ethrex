use alloc::sync::Arc;
#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};
use core::cmp::Ordering;

use crate::{
    InconsistentTreeError, PathRLP, Trie, TrieDB, TrieError, ValueRLP,
    nibbles::Nibbles,
    node::{Node, NodeRef},
};

pub struct TrieIterator {
    db: Box<dyn TrieDB>,
    // The stack contains the current traversed path and the next node to be traversed.
    // It proactively stacks all children of a branch after consuming it to reduce accesses to the database.
    // The stack is really used as a convoluted FIFO, so elements are added in the reverse order they will be popped.
    // This avoids extra copies caused by taking elements from the front.
    stack: Vec<(Nibbles, NodeRef)>,
    /// First database, RLP-decode, missing-node, or hash-mismatch error observed during
    /// [`Self::advance`] or [`Self::next`], so callers like `flatkeyvalue_generator` never
    /// confuse an aborted traversal with clean exhaustion.
    last_error: Option<TrieError>,
}

impl TrieIterator {
    pub(crate) fn new(trie: Trie) -> Self {
        let mut stack = Vec::new();
        if trie.root.is_valid() {
            stack.push((Nibbles::default(), trie.root));
        }
        Self {
            db: trie.db,
            stack,
            last_error: None,
        }
    }

    /// Takes and returns the first trie/database error encountered during iteration or seek,
    /// if any. Callers requiring completeness MUST check this after exhausting the iterator.
    pub fn take_error(&mut self) -> Option<TrieError> {
        self.last_error.take()
    }

    /// Position the iterator to the first leaf >= key.
    /// Manually push the correct nodes to the stack so iteration doesn't rewind back
    /// to left children of a traversed branch node.
    pub fn advance(&mut self, key: PathRLP) -> Result<(), TrieError> {
        let Some((root_path, root_ref)) = self.stack.pop() else {
            return Ok(());
        };

        // Pushes the first nodes that are equal or greater than the prefixes
        // of the `key`, recursively, skipping non-leaf nodes and manually adding
        // right children of traversed branches.
        #[allow(
            clippy::arithmetic_side_effects,
            clippy::as_conversions,
            clippy::indexing_slicing
        )]
        fn first_ge(
            db: &dyn TrieDB,
            prefix_nibbles: Nibbles,
            mut target_nibbles: Nibbles,
            node: NodeRef,
            new_stack: &mut Vec<(Nibbles, NodeRef)>,
            last_error: &mut Option<TrieError>,
        ) -> Result<(), TrieError> {
            let mut next_node = match node.get_node_checked(db, prefix_nibbles.clone()) {
                Ok(Some(n)) => n,
                Ok(None) => {
                    if last_error.is_none() {
                        *last_error = Some(TrieError::InconsistentTree(Box::new(
                            InconsistentTreeError::RootNotFoundNoHash,
                        )));
                    }
                    return Ok(());
                }
                Err(err) => {
                    if last_error.is_none() {
                        *last_error = Some(err);
                    }
                    return Ok(());
                }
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
                            last_error,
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
                                last_error,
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
            &mut self.last_error,
        )?;
        // We add nodes before recursing, so they're backwards.
        self.stack.reverse();
        Ok(())
    }
}

impl Iterator for TrieIterator {
    type Item = (Nibbles, Node);

    #[allow(clippy::as_conversions)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.stack.is_empty() {
            return None;
        };
        // Fetch the last node in the stack
        let (mut path, next_node_ref) = self.stack.pop()?;
        let next_node = match next_node_ref.get_node_checked(self.db.as_ref(), path.clone()) {
            Ok(Some(node)) => node,
            Ok(None) => {
                if self.last_error.is_none() {
                    self.last_error = Some(TrieError::InconsistentTree(Box::new(
                        InconsistentTreeError::RootNotFoundNoHash,
                    )));
                }
                self.stack.clear();
                return None;
            }
            Err(err) => {
                if self.last_error.is_none() {
                    self.last_error = Some(err);
                }
                self.stack.clear();
                return None;
            }
        };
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
