#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, string::ToString, vec::Vec};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;

use crate::ValueRLP;
use crate::nibbles::Nibbles;
use crate::node::NodeRemoveResult;
use crate::node_hash::NodeHash;
use crate::{
    TrieDB,
    error::{ExtensionNodeErrorData, InconsistentTreeError, TrieError},
};

use super::{BranchNode, Node, NodeRef, ValueOrHash};

/// Extension Node of an an Ethereum Compatible Patricia Merkle Trie
/// Contains the node's prefix and a its child node hash, doesn't store any value
#[derive(
    Debug,
    Clone,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
    rkyv::Serialize,
    rkyv::Deserialize,
    rkyv::Archive,
)]
pub struct ExtensionNode {
    pub prefix: Nibbles,
    pub child: NodeRef,
}

/// An external hash at the path of the child would replace it, and one above it would hold the
/// child as well.
fn external_hash_over_child() -> TrieError {
    TrieError::Verify("attempt to override proof node with external hash".to_string())
}

impl ExtensionNode {
    /// Creates a new extension node given its child hash and prefix
    pub const fn new(prefix: Nibbles, child: NodeRef) -> Self {
        Self { prefix, child }
    }

    /// Zero-allocation slice-cursor variant of [`get`](Self::get).
    #[inline]
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(crate) fn get_slice(
        &self,
        db: &dyn TrieDB,
        full_path: &[u8],
        pos: usize,
    ) -> Result<Option<ValueRLP>, TrieError> {
        let pref = self.prefix.as_ref();
        if full_path[pos..].starts_with(pref) {
            let next_pos = pos + pref.len();
            match &self.child {
                NodeRef::Node(node, _) => node.get_slice(db, full_path, next_pos),
                NodeRef::Hash(hash @ NodeHash::Inline(_)) => {
                    Node::decode(hash.as_ref())?.get_slice(db, full_path, next_pos)
                }
                NodeRef::Hash(_) => {
                    let Some(child) = db.get_decoded(&full_path[..next_pos])? else {
                        let cur = Nibbles::from_slice(&full_path[..next_pos]);
                        return Err(TrieError::InconsistentTree(Box::new(
                            InconsistentTreeError::ExtensionNodeChildNotFound(
                                ExtensionNodeErrorData {
                                    node_hash: self
                                        .child
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_hash: self
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_prefix: self.prefix.clone(),
                                    node_path: cur,
                                },
                            ),
                        )));
                    };
                    child.get_slice(db, full_path, next_pos)
                }
            }
        } else {
            Ok(None)
        }
    }

    /// Zero-allocation slice-cursor variant of [`insert`](Self::insert).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(crate) fn insert_slice(
        &mut self,
        db: &dyn TrieDB,
        full_path: &[u8],
        pos: usize,
        value: ValueOrHash,
    ) -> Result<Option<Node>, TrieError> {
        let remaining = &full_path[pos..];
        let match_index = Nibbles::count_common_prefix_slices(remaining, self.prefix.as_ref());
        if match_index == remaining.len() && matches!(value, ValueOrHash::Hash(_)) {
            return Err(external_hash_over_child());
        }
        if match_index == self.prefix.len() {
            let next_pos = pos + match_index;
            let Some(child_node) = self.child.get_node_mut_slice(db, &full_path[..next_pos])?
            else {
                return Err(TrieError::InconsistentTree(Box::new(
                    InconsistentTreeError::ExtensionNodeChildNotFound(ExtensionNodeErrorData {
                        node_hash: self
                            .child
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_hash: self
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_prefix: self.prefix.clone(),
                        node_path: Nibbles::from_slice(&full_path[..next_pos]),
                    }),
                )));
            };
            child_node.insert_slice(db, full_path, next_pos, value)?;
            self.child.clear_hash();
            Ok(None)
        } else if match_index == 0 {
            let mut new_node = if self.prefix.len() == 1 {
                self.child.clone()
            } else {
                Node::from(ExtensionNode::new(
                    self.prefix.offset(1),
                    self.child.clone(),
                ))
                .into()
            };
            let mut choices = BranchNode::EMPTY_CHOICES;
            let mut branch_node = if self.prefix.at(0) == 16 {
                match new_node.get_node_mut_slice(db, &full_path[..pos])? {
                    Some(Node::Leaf(leaf)) => {
                        BranchNode::new_with_value(choices, leaf.value.clone())
                    }
                    Some(_) => {
                        return Err(TrieError::InconsistentTree(Box::new(
                            InconsistentTreeError::ExtensionNodeChildDiffers(
                                ExtensionNodeErrorData {
                                    node_hash: new_node
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_hash: self
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_prefix: self.prefix.clone(),
                                    node_path: Nibbles::from_slice(&full_path[..pos]),
                                },
                            ),
                        )));
                    }
                    None => {
                        return Err(TrieError::InconsistentTree(Box::new(
                            InconsistentTreeError::ExtensionNodeChildNotFound(
                                ExtensionNodeErrorData {
                                    node_hash: new_node
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_hash: self
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_prefix: self.prefix.clone(),
                                    node_path: Nibbles::from_slice(&full_path[..pos]),
                                },
                            ),
                        )));
                    }
                }
            } else {
                choices[self.prefix.at(0)] = new_node;
                BranchNode::new(choices)
            };
            branch_node.insert_slice(db, full_path, pos, value)?;
            Ok(Some(branch_node.into()))
        } else {
            let mut new_extension =
                ExtensionNode::new(self.prefix.offset(match_index), self.child.clone());
            let new_node = new_extension
                .insert_slice(db, full_path, pos + match_index, value)?
                .unwrap_or(new_extension.into());
            self.prefix = self.prefix.slice(0, match_index);
            self.child = new_node.into();
            Ok(None)
        }
    }

    /// Retrieves a value from the subtrie originating from this node given its path
    pub fn get(&self, db: &dyn TrieDB, mut path: Nibbles) -> Result<Option<ValueRLP>, TrieError> {
        // If the path is prefixed by this node's prefix, delegate to its child.
        // Otherwise, no value is present.
        if path.skip_prefix(&self.prefix) {
            let child_node = self.child.get_node(db, path.current())?.ok_or_else(|| {
                TrieError::InconsistentTree(Box::new(
                    InconsistentTreeError::ExtensionNodeChildNotFound(ExtensionNodeErrorData {
                        node_hash: self
                            .child
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_hash: self
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_prefix: self.prefix.clone(),
                        node_path: path.current(),
                    }),
                ))
            })?;

            child_node.get(db, path)
        } else {
            Ok(None)
        }
    }

    /// Inserts a value into the subtrie originating from this node and returns the new root of the subtrie.
    /// If the new root happens to be `self` (potentially mutated), returns None. Otherwise, returns Some(node).
    #[allow(clippy::indexing_slicing)]
    pub fn insert(
        &mut self,
        db: &dyn TrieDB,
        path: Nibbles,
        value: ValueOrHash,
    ) -> Result<Option<Node>, TrieError> {
        /* Possible flow paths:
            * Prefix fully matches path
            Extension { prefix, child } -> Extension { prefix , child' } (insert into child)
            * No match between path and prefix
            Extension { prefix, child } -> Branch { [ ] childValue } (insert into new branch node)
            Extension { prefix, child }  -> Branch { [ child ] None } (insert into new branch node)
            Extension { prefix, child }  -> Branch { [ Extension { prefix[1..], child } ] None } (insert into new branch node)
            * Prefix partially matches path
            Extension { prefix, child } -> Extension { prefix[..match], Extension { path[match..] child } } (insert into new extension node)
        */
        let match_index = path.count_prefix(&self.prefix);
        if match_index == path.len() && matches!(value, ValueOrHash::Hash(_)) {
            return Err(external_hash_over_child());
        }
        if match_index == self.prefix.len() {
            let path = path.offset(match_index);
            // Insert into child node
            let Some(child_node) = self.child.get_node_mut(db, path.current())? else {
                return Err(TrieError::InconsistentTree(Box::new(
                    InconsistentTreeError::ExtensionNodeChildNotFound(ExtensionNodeErrorData {
                        node_hash: self
                            .child
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_hash: self
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_prefix: self.prefix.clone(),
                        node_path: path.current(),
                    }),
                )));
            };
            child_node.insert(db, path, value)?;
            self.child.clear_hash();
            Ok(None)
        } else if match_index == 0 {
            let mut new_node = if self.prefix.len() == 1 {
                self.child.clone()
            } else {
                Node::from(ExtensionNode::new(
                    self.prefix.offset(1),
                    self.child.clone(),
                ))
                .into()
            };
            let mut choices = BranchNode::EMPTY_CHOICES;
            let mut branch_node = if self.prefix.at(0) == 16 {
                // Child is keyed at own_path ++ prefix (see NodeRef::commit).
                match new_node.get_node_mut(db, path.current().concat(&self.prefix))? {
                    Some(Node::Leaf(leaf)) => {
                        BranchNode::new_with_value(choices, leaf.value.clone())
                    }
                    Some(_) => {
                        return Err(TrieError::InconsistentTree(Box::new(
                            InconsistentTreeError::ExtensionNodeChildDiffers(
                                ExtensionNodeErrorData {
                                    node_hash: new_node
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_hash: self
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_prefix: self.prefix.clone(),
                                    node_path: path.current().concat(&self.prefix),
                                },
                            ),
                        )));
                    }
                    None => {
                        return Err(TrieError::InconsistentTree(Box::new(
                            InconsistentTreeError::ExtensionNodeChildNotFound(
                                ExtensionNodeErrorData {
                                    node_hash: new_node
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_hash: self
                                        .compute_hash(&NativeCrypto)
                                        .finalize(&NativeCrypto),
                                    extension_node_prefix: self.prefix.clone(),
                                    node_path: path.current().concat(&self.prefix),
                                },
                            ),
                        )));
                    }
                }
            } else {
                choices[self.prefix.at(0)] = new_node;
                BranchNode::new(choices)
            };
            branch_node.insert(db, path, value)?;
            Ok(Some(branch_node.into()))
        } else {
            let mut new_extension =
                ExtensionNode::new(self.prefix.offset(match_index), self.child.clone());
            let new_node = new_extension
                .insert(db, path.offset(match_index), value)?
                .unwrap_or(new_extension.into());
            self.prefix = self.prefix.slice(0, match_index);
            self.child = new_node.into();
            Ok(None)
        }
    }

    pub fn remove(
        &mut self,
        db: &dyn TrieDB,
        mut path: Nibbles,
    ) -> Result<(Option<NodeRemoveResult>, Option<ValueRLP>), TrieError> {
        /* Possible flow paths:
            Extension { prefix, child } -> Extension { prefix, child } (no removal)
            Extension { prefix, child } -> None (If child.remove = None)
            Extension { prefix, child } -> Extension { prefix, ChildBranch } (if child.remove = Branch)
            Extension { prefix, child } -> ChildExtension { SelfPrefix+ChildPrefix, ChildExtensionChild } (if child.remove = Extension)
            Extension { prefix, child } -> ChildLeaf (if child.remove = Leaf)
        */

        // Check if the value is part of the child subtrie according to the prefix
        if path.skip_prefix(&self.prefix) {
            let Some(child_node) = self.child.get_node_mut(db, path.current())? else {
                return Err(TrieError::InconsistentTree(Box::new(
                    InconsistentTreeError::ExtensionNodeChildNotFound(ExtensionNodeErrorData {
                        node_hash: self
                            .child
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_hash: self
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_prefix: self.prefix.clone(),
                        node_path: path.current(),
                    }),
                )));
            };
            // Remove value from child subtrie
            let (empty_trie, old_value) = child_node.remove(db, path)?;
            // Restructure node based on removal
            let result = if empty_trie {
                Ok((None, old_value))
            } else {
                let node = match child_node {
                    // Already a branch node in-place inside self.child
                    Node::Branch(_) => NodeRemoveResult::Mutated,
                    // If it is an extension replace self with it after updating its prefix
                    Node::Extension(extension_node) => {
                        let mut extension_node = extension_node.take();
                        let mut self_node = self.take();
                        self_node.prefix.extend(&extension_node.prefix);
                        extension_node.prefix = self_node.prefix;
                        NodeRemoveResult::New(extension_node.into())
                    }
                    // If it is a leaf node replace self with it
                    Node::Leaf(leaf_node) => {
                        let mut leaf_node = leaf_node.take();
                        let mut self_node = self.take();
                        self_node.prefix.extend(&leaf_node.partial);
                        leaf_node.partial = self_node.prefix;
                        NodeRemoveResult::New(leaf_node.into())
                    }
                };
                Ok((Some(node), old_value))
            };
            self.child.clear_hash();
            result
        } else {
            Ok((Some(NodeRemoveResult::Mutated), None))
        }
    }

    /// Computes the node's hash
    pub fn compute_hash(&self, crypto: &(impl Crypto + ?Sized)) -> NodeHash {
        self.compute_hash_no_alloc(&mut vec![], crypto)
    }

    /// Computes the node's hash, using the provided buffer
    pub fn compute_hash_no_alloc(
        &self,
        buf: &mut Vec<u8>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        buf.clear();
        self.encode_into_vec(buf);
        let hash = NodeHash::from_encoded(buf, crypto);
        buf.clear();
        hash
    }

    /// Traverses own subtrie until reaching the node containing `path`
    /// Appends all encoded nodes traversed to `node_path` (including self)
    /// Only nodes with encoded len over or equal to 32 bytes are included
    pub fn get_path(
        &self,
        db: &dyn TrieDB,
        mut path: Nibbles,
        node_path: &mut Vec<Vec<u8>>,
    ) -> Result<(), TrieError> {
        // Add self to node_path (if not inlined in parent)
        let encoded = self.encode_to_vec();
        if encoded.len() >= 32 {
            node_path.push(encoded);
        };
        // Continue to child
        if path.skip_prefix(&self.prefix) {
            let child_node = self.child.get_node(db, path.current())?.ok_or_else(|| {
                TrieError::InconsistentTree(Box::new(
                    InconsistentTreeError::ExtensionNodeChildNotFound(ExtensionNodeErrorData {
                        node_hash: self
                            .child
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_hash: self
                            .compute_hash(&NativeCrypto)
                            .finalize(&NativeCrypto),
                        extension_node_prefix: self.prefix.clone(),
                        node_path: path.current(),
                    }),
                ))
            })?;
            child_node.get_path(db, path, node_path)?;
        }
        Ok(())
    }

    /// Creates a new node by emptying `self` prefix and cloning the child ref
    ///
    /// This is a way to "consume" the node when we just have a mutable reference to it
    pub fn take(&mut self) -> Self {
        ExtensionNode {
            prefix: self.prefix.take(),
            child: self.child.clone(),
        }
    }
}

#[cfg(test)]
mod test {
    use ethereum_types::H256;
    use ethrex_crypto::NativeCrypto;
    use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};

    use super::*;
    use crate::{Trie, node::LeafNode, pmt_node};

    /// At the path of the child, a hash would replace it. Above it, the node that the hash names
    /// would hold the child as well.
    #[test]
    fn insert_hash_at_or_above_the_child_is_an_error() {
        let trie = Trie::new_temp();
        let child = NodeHash::Hashed(H256([0x11; 32]));
        let extension = ExtensionNode::new(Nibbles::from_slice(&[0, 1]), child.into());
        let hash = || ValueOrHash::Hash(NodeHash::Hashed(H256([0xcd; 32])));
        for path in [&[][..], &[0], &[0, 1]] {
            let mut node = extension.clone();
            assert!(
                matches!(
                    node.insert(trie.db.as_ref(), Nibbles::from_slice(path), hash()),
                    Err(TrieError::Verify(_))
                ),
                "path {path:?}"
            );
            assert!(
                matches!(
                    node.insert_slice(trie.db.as_ref(), path, 0, hash()),
                    Err(TrieError::Verify(_))
                ),
                "path {path:?}"
            );
            assert_eq!(node, extension, "path {path:?}");
        }
    }

    #[test]
    fn new() {
        let node = ExtensionNode::new(Nibbles::default(), Default::default());

        assert_eq!(node.prefix.len(), 0);
        assert_eq!(node.child, Default::default());
    }

    #[test]
    fn get_some() {
        let trie = Trie::new_temp();
        let node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x12, 0x34, 0x56, 0x78] },
                1 => leaf { vec![16] => vec![0x34, 0x56, 0x78, 0x9A] },
            } }
        };

        assert_eq!(
            node.get(trie.db.as_ref(), Nibbles::from_bytes(&[0x00]))
                .unwrap(),
            Some(vec![0x12, 0x34, 0x56, 0x78]),
        );
        assert_eq!(
            node.get(trie.db.as_ref(), Nibbles::from_bytes(&[0x01]))
                .unwrap(),
            Some(vec![0x34, 0x56, 0x78, 0x9A]),
        );
    }

    #[test]
    fn get_none() {
        let trie = Trie::new_temp();
        let node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x12, 0x34, 0x56, 0x78] },
                1 => leaf { vec![16] => vec![0x34, 0x56, 0x78, 0x9A] },
            } }
        };

        assert_eq!(
            node.get(trie.db.as_ref(), Nibbles::from_bytes(&[0x02]))
                .unwrap(),
            None,
        );
    }

    #[test]
    fn insert_passthrough() {
        let trie = Trie::new_temp();
        let mut node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x12, 0x34, 0x56, 0x78] },
                1 => leaf { vec![16] => vec![0x34, 0x56, 0x78, 0x9A] },
            } }
        };

        let none = node
            .insert(
                trie.db.as_ref(),
                Nibbles::from_bytes(&[0x02]),
                Vec::new().into(),
            )
            .unwrap();
        assert!(none.is_none());

        assert_eq!(node.prefix.as_ref(), &[0]);
    }

    #[test]
    fn insert_branch() {
        let trie = Trie::new_temp();
        let mut node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x12, 0x34, 0x56, 0x78] },
                1 => leaf { vec![16] => vec![0x34, 0x56, 0x78, 0x9A] },
            } }
        };

        let node = node
            .insert(
                trie.db.as_ref(),
                Nibbles::from_bytes(&[0x10]),
                vec![0x20].into(),
            )
            .unwrap();
        let node = match node {
            Some(Node::Branch(x)) => x,
            _ => panic!("expected a branch node"),
        };
        assert_eq!(
            node.get(trie.db.as_ref(), Nibbles::from_bytes(&[0x10]))
                .unwrap(),
            Some(vec![0x20])
        );
    }

    #[test]
    fn insert_branch_extension() {
        let trie = Trie::new_temp();
        let mut node = pmt_node! { @(trie)
            extension { [0, 0], branch {
                0 => leaf { vec![16] => vec![0x12, 0x34, 0x56, 0x78] },
                1 => leaf { vec![16]=> vec![0x34, 0x56, 0x78, 0x9A] },
            } }
        };

        let node = node
            .insert(
                trie.db.as_ref(),
                Nibbles::from_bytes(&[0x10]),
                vec![0x20].into(),
            )
            .unwrap();
        let node = match node {
            Some(Node::Branch(x)) => x,
            _ => panic!("expected a branch node"),
        };
        assert_eq!(
            node.get(trie.db.as_ref(), Nibbles::from_bytes(&[0x10]))
                .unwrap(),
            Some(vec![0x20])
        );
    }

    #[test]
    fn insert_extension_branch() {
        let trie = Trie::new_temp();
        let mut node = pmt_node! { @(trie)
            extension { [0, 0], branch {
                0 => leaf { vec![16] => vec![0x12, 0x34, 0x56, 0x78] },
                1 => leaf { vec![16] => vec![0x34, 0x56, 0x78, 0x9A] },
            } }
        };

        let path = Nibbles::from_bytes(&[0x01]);
        let value = vec![0x02];

        let none = node
            .insert(trie.db.as_ref(), path.clone(), value.clone().into())
            .unwrap();

        assert!(none.is_none());
        assert_eq!(node.get(trie.db.as_ref(), path).unwrap(), Some(value));
    }

    #[test]
    fn insert_extension_branch_extension() {
        let trie = Trie::new_temp();
        let mut node = pmt_node! { @(trie)
            extension { [0, 0], branch {
                0 => leaf { vec![16] => vec![0x12, 0x34, 0x56, 0x78] },
                1 => leaf { vec![16] => vec![0x34, 0x56, 0x78, 0x9A] },
            } }
        };

        let path = Nibbles::from_bytes(&[0x01]);
        let value = vec![0x04];

        let none = node
            .insert(trie.db.as_ref(), path.clone(), value.clone().into())
            .unwrap();

        assert!(none.is_none());
        assert_eq!(node.get(trie.db.as_ref(), path).unwrap(), Some(value));
    }

    #[test]
    fn remove_none() {
        let trie = Trie::new_temp();
        let mut node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x00] },
                1 => leaf { vec![16] => vec![0x01] },
            } }
        };

        let (node, value) = node
            .remove(trie.db.as_ref(), Nibbles::from_bytes(&[0x02]))
            .unwrap();

        assert!(matches!(node, Some(NodeRemoveResult::Mutated)));
        assert_eq!(value, None);
    }

    #[test]
    fn remove_into_leaf() {
        let trie = Trie::new_temp();
        let mut node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x00] },
                1 => leaf { vec![16] => vec![0x01] },
            } }
        };

        let (node, value) = node
            .remove(trie.db.as_ref(), Nibbles::from_bytes(&[0x01]))
            .unwrap();

        assert!(matches!(node, Some(NodeRemoveResult::New(Node::Leaf(_)))));
        assert_eq!(value, Some(vec![0x01]));
    }

    #[test]
    fn remove_into_extension() {
        let trie = Trie::new_temp();
        let mut node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x00] },
                1 => extension { [0], branch {
                    0 => leaf { vec![16] => vec![0x01, 0x00] },
                    1 => leaf { vec![16] => vec![0x01, 0x01] },
                } },
            } }
        };

        let (node, value) = node
            .remove(trie.db.as_ref(), Nibbles::from_bytes(&[0x00]))
            .unwrap();

        assert!(matches!(
            node,
            Some(NodeRemoveResult::New(Node::Extension(_)))
        ));
        assert_eq!(value, Some(vec![0x00]));
    }

    #[test]
    fn compute_hash() {
        /*
        Extension {
            [0, 0]
            Branch { [
               0: Leaf { [0, 16], [0x12, 0x34] }
               1: Leaf { [0, 16], [0x56, 0x78] }
            }
        }
        */
        let leaf_node_a = LeafNode::new(Nibbles::from_hex(vec![0, 16]), vec![0x12, 0x34]);
        let leaf_node_b = LeafNode::new(Nibbles::from_hex(vec![0, 16]), vec![0x56, 0x78]);
        let mut choices = BranchNode::EMPTY_CHOICES;
        choices[0] = leaf_node_a.compute_hash(&NativeCrypto).into();
        choices[1] = leaf_node_b.compute_hash(&NativeCrypto).into();
        let branch_node = BranchNode::new(choices);
        let node = ExtensionNode::new(
            Nibbles::from_hex(vec![0, 0]),
            branch_node.compute_hash(&NativeCrypto).into(),
        );

        assert_eq!(
            node.compute_hash(&NativeCrypto).as_ref(),
            &[
                0xDD, 0x82, 0x00, 0x00, 0xD9, 0xC4, 0x30, 0x82, 0x12, 0x34, 0xC4, 0x30, 0x82, 0x56,
                0x78, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80,
                0x80, 0x80,
            ],
        );
    }

    #[test]
    fn compute_hash_long() {
        /*
        Extension {
            [0, 0]
            Branch { [
                0: Leaf { [0, 16], [0x12, 0x34, 0x56, 0x78, 0x9A] }
                1: Leaf { [0, 16], [0x34, 0x56, 0x78, 0x9A, 0xBC] }
            }
        }
        */
        let leaf_node_a = LeafNode::new(
            Nibbles::from_hex(vec![0, 16]),
            vec![0x12, 0x34, 0x56, 0x78, 0x9A],
        );
        let leaf_node_b = LeafNode::new(
            Nibbles::from_hex(vec![0, 16]),
            vec![0x34, 0x56, 0x78, 0x9A, 0xBC],
        );
        let mut choices = BranchNode::EMPTY_CHOICES;
        choices[0] = leaf_node_a.compute_hash(&NativeCrypto).into();
        choices[1] = leaf_node_b.compute_hash(&NativeCrypto).into();
        let branch_node = BranchNode::new(choices);
        let node = ExtensionNode::new(
            Nibbles::from_hex(vec![0, 0]),
            branch_node.compute_hash(&NativeCrypto).into(),
        );

        assert_eq!(
            node.compute_hash(&NativeCrypto).as_ref(),
            &[
                0xFA, 0xBA, 0x42, 0x79, 0xB3, 0x9B, 0xCD, 0xEB, 0x7C, 0x53, 0x0F, 0xD7, 0x6E, 0x5A,
                0xA3, 0x48, 0xD3, 0x30, 0x76, 0x26, 0x14, 0x84, 0x55, 0xA0, 0xAE, 0xFE, 0x0F, 0x52,
                0x89, 0x5F, 0x36, 0x06,
            ],
        );
    }

    #[test]
    fn insert_leaf_flag_prefix_hashed_child_db_key() {
        use crate::db::InMemoryTrieDB;
        use crate::node_hash::NodeHash;

        let db = InMemoryTrieDB::new_empty();
        let value = vec![0xAB; 40];
        let leaf = LeafNode::new(Nibbles::from_hex(vec![16]), value.clone());
        let enc = Node::from(leaf).encode_to_vec();
        let hash = NodeHash::from_encoded(&enc, &NativeCrypto);
        assert!(
            matches!(hash, NodeHash::Hashed(_)),
            "leaf must be Hashed so the path-keyed DB read is exercised"
        );

        let own_path = Nibbles::default();
        let child_key = own_path.concat(&Nibbles::from_hex(vec![16]));
        db.put(child_key.clone(), enc).unwrap();

        // Leaf is stored under own_path ++ prefix, not under own_path.
        assert!(db.get(own_path).unwrap().is_none());
        assert!(db.get(child_key).unwrap().is_some());

        let mut ext = ExtensionNode::new(Nibbles::from_hex(vec![16]), hash.into());
        let result = ext.insert(&db, Nibbles::from_bytes(&[0x00]), vec![0x01].into());
        let node = result.expect("child must load at own_path ++ prefix");
        let Some(Node::Branch(branch)) = node else {
            panic!("expected branch node, got {node:?}");
        };
        assert_eq!(branch.value, value);
        assert!(branch.choices[0].is_valid());
        assert_eq!(
            branch.get(&db, Nibbles::from_bytes(&[0x00])).unwrap(),
            Some(vec![0x01])
        );
    }

    #[test]
    fn insert_leaf_flag_prefix_hashed_child_nested_own_path() {
        use crate::db::InMemoryTrieDB;
        use crate::node_hash::NodeHash;

        let db = InMemoryTrieDB::new_empty();
        let value = vec![0xCD; 40];
        let leaf = LeafNode::new(Nibbles::from_hex(vec![16]), value.clone());
        let enc = Node::from(leaf).encode_to_vec();
        let hash = NodeHash::from_encoded(&enc, &NativeCrypto);
        assert!(matches!(hash, NodeHash::Hashed(_)));

        let own_path = Nibbles::from_hex(vec![5]);
        let child_key = own_path.concat(&Nibbles::from_hex(vec![16]));
        db.put(child_key.clone(), enc).unwrap();

        assert!(db.get(own_path.clone()).unwrap().is_none());
        assert!(db.get(child_key).unwrap().is_some());

        let mut ext = ExtensionNode::new(Nibbles::from_hex(vec![16]), hash.into());
        // Path after descending through branch choice 5.
        let mut path = Nibbles::from_bytes(&[0x50]); // [5, 0, 16]
        assert_eq!(path.next(), Some(5));
        assert_eq!(path.current().as_ref(), &[5]);

        let result = ext.insert(&db, path, vec![0x02].into());
        let node = result.expect("child must load at nested own_path ++ prefix");
        let Some(Node::Branch(branch)) = node else {
            panic!("expected branch node, got {node:?}");
        };
        assert_eq!(branch.value, value);
        assert!(branch.choices[0].is_valid());
        assert_eq!(
            branch.get(&db, Nibbles::from_hex(vec![0, 16])).unwrap(),
            Some(vec![0x02])
        );
    }

    #[test]
    fn insert_leaf_flag_prefix_embedded_child_ok() {
        use crate::db::InMemoryTrieDB;

        let db = InMemoryTrieDB::new_empty();
        let leaf = LeafNode::new(Nibbles::from_hex(vec![16]), vec![0xAB; 40]);
        let mut ext = ExtensionNode::new(Nibbles::from_hex(vec![16]), Node::from(leaf).into());
        let result = ext.insert(&db, Nibbles::from_bytes(&[0x00]), vec![0x01].into());
        assert!(
            matches!(result, Ok(Some(Node::Branch(_)))),
            "embedded child must ignore the DB key; got {result:?}"
        );
    }

    #[test]
    fn symmetric_encoding_a() {
        let node: Node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x12, 0x34, 0x56, 0x78] },
                1 => leaf { vec![16] => vec![0x34, 0x56, 0x78, 0x9A] },
            } }
        }
        .into();
        assert_eq!(Node::decode(&node.encode_to_vec()).unwrap(), node)
    }

    #[test]
    fn symmetric_encoding_b() {
        let node: Node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x00] },
                1 => extension { [0], branch {
                    0 => leaf { vec![16] => vec![0x01, 0x00] },
                    1 => leaf { vec![16] => vec![0x01, 0x01] },
                } },
            } }
        }
        .into();

        assert_eq!(Node::decode(&node.encode_to_vec()).unwrap(), node)
    }

    #[test]
    fn symmetric_encoding_c() {
        let node: Node = pmt_node! { @(trie)
            extension { [0], branch {
                0 => leaf { vec![16] => vec![0x00] },
                1 => extension { [0], branch {
                    0 => leaf { vec![16] => vec![0x01, 0x00] },
                    1 => leaf { vec![16] => vec![0x01, 0x01] },
                    2 => leaf { vec![16] => vec![0x01, 0x00] },
                    3 => leaf { vec![16] => vec![0x03, 0x01] },
                    4 => leaf { vec![16] => vec![0x04, 0x00] },
                    5 => leaf { vec![16] => vec![0x05, 0x01] },
                    6 => leaf { vec![16] => vec![0x06, 0x00] },
                    7 => leaf { vec![16] => vec![0x07, 0x01] },
                    8 => leaf { vec![16] => vec![0x08, 0x00] },
                    9 => leaf { vec![16] => vec![0x09, 0x01] },
                    10 => leaf { vec![16] => vec![0x10, 0x00] },
                    11 => leaf { vec![16] => vec![0x11, 0x01] },
                } },
            } }
        }
        .into();
        assert_eq!(Node::decode(&node.encode_to_vec()).unwrap(), node)
    }
}
