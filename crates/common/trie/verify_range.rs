use alloc::collections::{BTreeMap, VecDeque};
#[cfg(not(feature = "std"))]
use alloc::{
    string::{String, ToString},
    vec::Vec,
};

use ethereum_types::H256;
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::decode::RLPDecode;

use crate::{
    ProofTrie, Trie, TrieError, TrieNode, ValueRLP,
    nibbles::Nibbles,
    node::{Node, NodeRef},
    node_hash::NodeHash,
};

fn validate_leaves(keys: &[H256], values: &[ValueRLP]) -> Result<(), TrieError> {
    // Validate range
    if keys.len() != values.len() {
        return Err(TrieError::Verify(format!(
            "inconsistent proof data, got {} keys and {} values",
            keys.len(),
            values.len()
        )));
    }
    // Check that the key range is monotonically increasing
    for pair in keys.windows(2) {
        if let [prev, next] = pair
            && prev >= next
        {
            return Err(TrieError::Verify(String::from(
                "key range is not monotonically increasing",
            )));
        }
    }
    // Check for empty values
    if values.iter().any(|value| value.is_empty()) {
        return Err(TrieError::Verify(String::from(
            "value range contains empty value",
        )));
    }

    Ok(())
}

/// Verify a complete leaf set and return the encoded trie nodes for bulk
/// persistence. A partial range cannot use this path, since its missing
/// branches contribute to the root.
pub fn verify_complete_range(
    root: H256,
    keys: &[H256],
    values: &[ValueRLP],
) -> Result<Vec<TrieNode>, TrieError> {
    let mut nodes = Vec::new();
    verify_full_trie(root, keys, values, &mut nodes, true)?;
    Ok(nodes)
}

fn verify_full_trie(
    root: H256,
    keys: &[H256],
    values: &[ValueRLP],
    nodes: &mut Vec<TrieNode>,
    flat_rows: bool,
) -> Result<(), TrieError> {
    validate_leaves(keys, values)?;
    let mut trie = Trie::stateless();
    for (key, value) in keys.iter().zip(values) {
        trie.insert(key.0.to_vec(), value.clone())?;
    }
    let hash = if flat_rows || keys.is_empty() {
        let (hash, rows) = trie.collect_changes_since_last_hash(&NativeCrypto);
        *nodes = rows;
        hash
    } else {
        trie.root
            .commit_range_nodes(nodes, &NativeCrypto)
            .finalize(&NativeCrypto)
    };
    if hash != root {
        return Err(TrieError::Verify(format!(
            "invalid proof, expected root hash {root}, got  {hash}",
        )));
    }
    Ok(())
}

/// Verifies that the key value range belongs to the trie with the given root given the edge proofs for the range
/// Also returns true if there is more state to be fetched (aka if there are more keys to the right of the given range)
pub fn verify_range(
    root: H256,
    left_bound: &H256,
    keys: &[H256],
    values: &[ValueRLP],
    proof: &[Vec<u8>],
) -> Result<bool, TrieError> {
    verify_range_inner(root, left_bound, keys, values, proof, None)
}

/// Verify a range and retain the encoded nodes built while checking the root.
/// The boolean indicates more keys to the right. Nodes on either boundary
/// can reference missing children and must not be published as complete
/// subtrees until those children are available. Proof-only checks (an empty
/// range or a single key exactly at the left bound) yield no nodes.
pub fn verify_range_with_nodes(
    root: H256,
    left_bound: &H256,
    keys: &[H256],
    values: &[ValueRLP],
    proof: &[Vec<u8>],
) -> Result<(bool, Vec<TrieNode>), TrieError> {
    let mut nodes = Vec::new();
    let more = verify_range_inner(root, left_bound, keys, values, proof, Some(&mut nodes))?;
    Ok((more, nodes))
}

fn verify_range_inner(
    root: H256,
    left_bound: &H256,
    keys: &[H256],
    values: &[ValueRLP],
    proof: &[Vec<u8>],
    output: Option<&mut Vec<TrieNode>>,
) -> Result<bool, TrieError> {
    if proof.is_empty() {
        if let Some(nodes) = output {
            verify_full_trie(root, keys, values, nodes, false)?;
        } else {
            validate_leaves(keys, values)?;
            let mut trie = Trie::stateless();
            for (key, value) in keys.iter().zip(values) {
                trie.insert(key.0.to_vec(), value.clone())?;
            }
            let hash = trie.hash_no_commit(&NativeCrypto);
            if hash != root {
                return Err(TrieError::Verify(format!(
                    "invalid proof, expected root hash {root}, got  {hash}",
                )));
            }
        }
        return Ok(false);
    }
    validate_leaves(keys, values)?;
    let mut trie = Trie::stateless();

    // Special Case: One edge proof, no range given, there are no more values in the trie
    let (Some(first_key), Some(last_key)) = (keys.first(), keys.last()) else {
        // We need to check that the proof confirms the non-existance of the first key
        // and that there are no more elements to the right of the first key
        let result = process_proof_nodes(proof, root.into(), (*left_bound, None), None)?;
        if result.num_right_references > 0 || !result.left_value.is_empty() {
            return Err(TrieError::Verify(
                "no keys returned but more are available on the trie".to_string(),
            ));
        } else {
            return Ok(false);
        };
    };

    // Special Case: There is only one element and the two edge keys are the same
    if keys.len() == 1 && left_bound == last_key {
        // We need to check that the proof confirms the existence of the first key
        if left_bound != first_key {
            return Err(TrieError::Verify(
                "correct proof but invalid key".to_string(),
            ));
        }
        let result = process_proof_nodes(
            proof,
            root.into(),
            (*left_bound, Some(*last_key)),
            Some(*first_key),
        )?;
        if values.first().is_none_or(|v| result.left_value != *v) {
            return Err(TrieError::Verify(
                "correct proof but invalid data".to_string(),
            ));
        }
        return Ok(result.num_right_references > 0);
    }

    // Regular Case: Two edge proofs
    if left_bound >= last_key {
        return Err(TrieError::Verify("invalid edge keys".to_string()));
    }

    // Process proofs to check if they are valid.
    let result = process_proof_nodes(
        proof,
        root.into(),
        (*left_bound, Some(*last_key)),
        Some(*first_key),
    )?;

    // Reconstruct the internal nodes by inserting the elements on the range
    for (key, value) in keys.iter().zip(values.iter()) {
        trie.insert(key.0.to_vec(), value.clone())?;
    }

    // Fill up the state with the nodes from the proof
    let mut trie = ProofTrie::from(trie);
    for (partial_path, external_ref) in result.external_references {
        trie.insert(partial_path, external_ref)?;
    }

    // Collect while hashing. A prior hash pass would mark the nodes clean.
    let hash = if let Some(output) = output {
        trie.0
            .root
            .commit_range_nodes(output, &NativeCrypto)
            .finalize(&NativeCrypto)
    } else {
        trie.hash(&NativeCrypto)
    };
    if hash != root {
        return Err(TrieError::Verify(format!(
            "invalid proof, expected root hash {root}, got  {hash}",
        )));
    }
    Ok(result.num_right_references > 0)
}

/// Parsed range proof
/// Has a mapping of node hashes to the encoded node data, useful for verifying the proof.
struct RangeProof<'a> {
    node_refs: BTreeMap<H256, &'a [u8]>,
}

impl<'a> From<&'a [Vec<u8>]> for RangeProof<'a> {
    fn from(proof: &'a [Vec<u8>]) -> Self {
        let node_refs = proof
            .iter()
            .map(|node| {
                let hash = H256(keccak_hash(node));
                let encoded_data = node.as_slice();
                (hash, encoded_data)
            })
            .collect();
        RangeProof { node_refs }
    }
}

impl RangeProof<'_> {
    /// Get a node by its hash, returning `None` if the node is not present in the proof.
    /// If the node is inline in the hash, it will be decoded directly from it.
    fn get_node(&self, hash: NodeHash) -> Result<Option<Node>, TrieError> {
        let encoded_node = match hash {
            NodeHash::Hashed(hash) => self.node_refs.get(&hash).copied(),
            NodeHash::Inline(_) => Some(hash.as_ref()),
        };
        Ok(encoded_node.map(Node::decode).transpose()?)
    }
}

/// Iterate over all provided proofs starting from the root and generate a set of hashes that fall
/// outside the verification bounds.
///
/// For example, calling this function with the proofs for the range `(hash_a, hash_b)` will return
/// all node references contained within those proofs except the ones that are contained between
/// `hash_a` and `hash_b` lexicographically.
///
/// Also returns the number of references strictly to the right of the bounds. If there is no right
/// bound, the left bound takes its place, so every node to the right of the left bound is counted.
/// A leaf of the proof is placed by its whole key, the path to it and then its own suffix.
struct ProofProcessingResult {
    external_references: Vec<(Nibbles, NodeHash)>,
    left_value: Vec<u8>,
    num_right_references: usize,
}

#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
fn process_proof_nodes(
    raw_proof: &[Vec<u8>],
    root: NodeHash,
    bounds: (H256, Option<H256>),
    first_key: Option<H256>,
) -> Result<ProofProcessingResult, TrieError> {
    let empty_suffix = bounds.1.is_none();
    // Convert `H256` bounds into `Nibble` bounds for convenience.
    let bounds = (
        Nibbles::from_bytes(&bounds.0.0),
        // In case there's no right bound, we use the left bound as the right bound.
        Nibbles::from_bytes(&bounds.1.unwrap_or(bounds.0).0),
    );
    let first_key = first_key.map(|first_key| Nibbles::from_bytes(&first_key.0));

    // Generate a map of node hashes to node data for obtaining proof nodes given their hashes.
    let proof = RangeProof::from(raw_proof);

    // Initialize the external references container.
    let mut external_references = Vec::new();
    let mut left_value = Vec::new();
    let mut num_right_references = 0;

    // Iterate over the proofs tree.
    //
    // The children are processed as follows:
    //   1. Nodes that fall within bounds will be filtered out.
    //   2. Nodes for which we have the proof will push themselves into the queue.
    //   3. Nodes for which we do not have the proof are treated as external references.
    let root_node = proof.get_node(root)?.ok_or(TrieError::Verify(format!(
        "root node missing from proof: {root:?}"
    )))?;
    // A root that is a leaf has no parent that visits it, so its key is placed here.
    let root_path = node_path(Nibbles::default(), &root_node);
    if matches!(root_node, Node::Leaf(_))
        && bounds.0.compare_prefix(&root_path).is_lt()
        && bounds.1.compare_prefix(&root_path).is_lt()
    {
        num_right_references += 1;
    }
    let mut stack = VecDeque::from_iter([(root_path, root_node)]);
    while let Some((mut current_path, current_node)) = stack.pop_front() {
        let value = match current_node {
            Node::Branch(node) => {
                for (index, choice) in node.choices.into_iter().enumerate() {
                    if !choice.is_valid() {
                        continue;
                    }
                    num_right_references += visit_child_node(
                        &mut stack,
                        &mut external_references,
                        &proof,
                        &bounds,
                        first_key.as_ref(),
                        current_path.append_new(index as u8),
                        choice,
                    )?;
                }
                node.value
            }
            Node::Extension(node) => {
                current_path.extend(&node.prefix);
                num_right_references += visit_child_node(
                    &mut stack,
                    &mut external_references,
                    &proof,
                    &bounds,
                    first_key.as_ref(),
                    current_path.clone(),
                    node.child,
                )?;
                Vec::new()
            }
            Node::Leaf(node) => {
                // Child leaves arrive with their partial path appended by
                // visit_child_node. A root leaf has no parent to do that.
                if current_path.as_ref().is_empty() {
                    current_path.extend(&node.partial);
                }
                // A right sibling is counted while walking branches. A leaf
                // sharing the requested prefix may diverge only in its suffix.
                if empty_suffix && bounds.0.compare_prefix(&current_path).is_le() {
                    return Err(TrieError::Verify(
                        "empty suffix proof contains a key at or after the requested start".into(),
                    ));
                }
                node.value
            }
        };

        if !value.is_empty() && current_path == bounds.0 {
            left_value = value;
        }
    }

    let result = ProofProcessingResult {
        external_references,
        left_value,
        num_right_references,
    };
    Ok(result)
}

/// The path of `node`, reached at `partial_path`, as far as the node alone tells it. The path to
/// a leaf can be a prefix of a bound, which leaves open the side of the bound its key is on, so
/// the suffix of the leaf is part of it.
fn node_path(mut partial_path: Nibbles, node: &Node) -> Nibbles {
    if let Node::Leaf(leaf) = node {
        partial_path.extend(&leaf.partial);
    }
    partial_path
}

fn visit_child_node(
    stack: &mut VecDeque<(Nibbles, Node)>,
    external_refs: &mut Vec<(Nibbles, NodeHash)>,
    proof: &RangeProof,
    (left_bound, right_bound): &(Nibbles, Nibbles),
    first_key: Option<&Nibbles>,
    partial_path: Nibbles,
    child: NodeRef,
) -> Result<usize, TrieError> {
    let NodeRef::Hash(hash) = child else {
        // This is unreachable because the nodes have just been decoded, therefore only
        // having hash references.
        unreachable!()
    };
    let node = proof.get_node(hash)?;
    let path = match &node {
        Some(node) => node_path(partial_path.clone(), node),
        None => partial_path.clone(),
    };
    let cmp_l = left_bound.compare_prefix(&path);
    let cmp_r = right_bound.compare_prefix(&path);

    // We don't process nodes that lie inside bounds
    // left_bound < path < right_bound
    if cmp_l.is_lt() && cmp_r.is_gt() {
        return Ok(0);
    }

    match node {
        Some(node) => {
            // Handle proofs of absences in the left bound.
            //
            // When the proof proves an absence, the left bound won't end up in a leaf
            // and there will not be a path that the external references can follow to
            // avoid inconsistent trie errors. In those cases, there will be subtrees
            // completely outside of the verification range. Since we have the hash of
            // the entire subtree within the proof, we can just treat it as an external
            // reference and ignore everything inside.
            //
            // This optimization should not be a problem because we're the ones that
            // have computed the hash of the subtree (it's not part of the proof)
            // therefore we can always be sure it's representing the data the proof has
            // provided.
            //
            // Note: The right bound cannot be a proof of absence because it cannot be
            //   specified externally, and is always keys.last(). In other words, if
            //   there is a right bound, it'll always exist.
            if first_key.is_some_and(|fk| fk.compare_prefix(&partial_path).is_gt()) {
                // The subtree is not part of the path to the first available key. Treat
                // the entire subtree as an external reference.
                external_refs.push((partial_path, hash));
            } else {
                if cmp_r.is_lt() {
                    external_refs.push((path.clone(), hash));
                }

                stack.push_back((path, node));
            }
        }
        None => {
            if cmp_l.is_eq() || cmp_r.is_eq() {
                return Err(TrieError::Verify(format!("proof node missing: {hash:?}")));
            }

            external_refs.push((partial_path, hash));
        }
    }

    // left_bound < path && right_bound < path
    let n_right_references = if cmp_l.is_lt() && cmp_r.is_lt() { 1 } else { 0 };

    Ok(n_right_references)
}

#[cfg(all(test, feature = "std"))]
mod complete_tests {
    use super::*;
    use crate::{InMemoryTrieDB, TrieDB};

    #[test]
    fn verified_nodes_reopen_and_cover_every_leaf() {
        let keys = [
            H256::from_low_u64_be(1),
            H256::from_low_u64_be(2),
            H256::repeat_byte(0xee),
        ];
        let values = [vec![1], vec![2], vec![3; 64]];
        let mut original = Trie::empty_in_memory();
        for (key, value) in keys.iter().zip(&values) {
            original
                .insert(key.0.to_vec(), value.clone())
                .expect("insert");
        }
        let root = original.hash_no_commit(&NativeCrypto);
        let nodes = verify_complete_range(root, &keys, &values).expect("valid complete trie");
        let db = InMemoryTrieDB::new_empty();
        db.put_batch(nodes).expect("persist");
        let reopened = Trie::open(Box::new(db), root);
        for (key, value) in keys.iter().zip(values) {
            assert_eq!(reopened.get(key.as_bytes()).expect("get"), Some(value));
        }
        assert!(verify_complete_range(root, &keys[..2], &[vec![1], vec![2]]).is_err());
    }

    #[test]
    fn range_nodes_require_a_valid_proof_and_omit_flat_rows() {
        let keys = [
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x22),
            H256::repeat_byte(0x33),
        ];
        let values = [vec![1; 32], vec![2; 32], vec![3; 32]];
        let mut trie = Trie::empty_in_memory();
        for (key, value) in keys.iter().zip(&values) {
            trie.insert(key.0.to_vec(), value.clone()).expect("insert");
        }
        let root = trie.hash_no_commit(&NativeCrypto);
        let start = H256::zero();
        let mut proof = trie.get_proof(&start.0).expect("left proof");
        proof.extend(trie.get_proof(&keys[1].0).expect("right proof"));
        let (more, nodes) = verify_range_with_nodes(root, &start, &keys[..2], &values[..2], &proof)
            .expect("valid partial range");
        assert!(more);
        assert!(!nodes.is_empty());
        assert!(nodes.iter().all(|(path, _)| !path.is_leaf()));
        let bad_values = [values[0].clone(), vec![42; 32]];
        assert!(verify_range_with_nodes(root, &start, &keys[..2], &bad_values, &proof).is_err());
        assert!(verify_range_with_nodes(root, &start, &keys[..2], &values[..2], &[]).is_err());

        let (more, nodes) =
            verify_range_with_nodes(root, &start, &keys, &values, &[]).expect("full range");
        assert!(!more);
        assert!(nodes.iter().all(|(path, _)| !path.is_leaf()));
        let db = InMemoryTrieDB::new_empty();
        db.put_batch(nodes).expect("persist");
        Trie::open(Box::new(db), root)
            .validate()
            .expect("complete trie");
    }

    #[test]
    fn complete_range_still_checks_order_and_shape() {
        let key = H256::zero();
        let mut trie = Trie::empty_in_memory();
        trie.insert(key.0.to_vec(), vec![1]).expect("insert");
        let root = trie.hash_no_commit(&NativeCrypto);
        // Identical duplicates would hash to the correct root if allowed.
        assert!(verify_complete_range(root, &[key, key], &[vec![1], vec![1]]).is_err());
        assert!(verify_complete_range(root, &[key], &[vec![1], vec![2]]).is_err());
        assert!(verify_complete_range(root, &[key], &[vec![]]).is_err());
        assert!(verify_complete_range(H256::zero(), &[key], &[vec![1]]).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key whose first nibbles are `head` and whose other nibbles are zero.
    fn key(head: &str) -> H256 {
        format!("{head:0<64}").parse().unwrap()
    }

    /// Verifies a reply with the keys `served`, from `origin` on, for the trie that holds
    /// `stored`, with the proof an honest peer sends: the paths to the origin and to the last
    /// key served.
    fn verify(stored: &[&str], origin: &str, served: &[&str]) -> Result<bool, TrieError> {
        let value = |key: &H256| [key.as_bytes(), &[0xab; 8]].concat();
        let mut trie = Trie::new_temp();
        for head in stored {
            let key = key(head);
            trie.insert(key.0.to_vec(), value(&key)).unwrap();
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        let keys: Vec<H256> = served.iter().map(|head| key(head)).collect();
        let values: Vec<ValueRLP> = keys.iter().map(value).collect();
        let origin = key(origin);
        let mut proof = trie.get_proof(origin.as_bytes()).unwrap();
        if let Some(last) = keys.last() {
            proof.extend(trie.get_proof(last.as_bytes()).unwrap());
        }
        verify_range(root, &origin, &keys, &values, &proof)
    }

    fn assert_empty_tail_rejected(stored: &[&str], origin: &str) {
        let result = verify(stored, origin, &[]);
        assert!(
            matches!(&result, Err(TrieError::Verify(reason))
                if reason.contains("no keys returned")
                    || reason.contains("a key at or after the requested start")),
            "{stored:?} from {origin}: {result:?}"
        );
    }

    fn assert_empty_tail_accepted(stored: &[&str], origin: &str) {
        let result = verify(stored, origin, &[]);
        assert!(
            matches!(result, Ok(false)),
            "{stored:?} from {origin}: {result:?}"
        );
    }

    /// The root of a trie with one key is a leaf, which holds the whole key as its suffix. An
    /// empty range is proven only when that key is before the origin.
    #[test]
    fn an_empty_tail_of_a_single_leaf_trie_needs_its_key_before_the_origin() {
        for origin in ["0", "1", "4f", "5", "501"] {
            assert_empty_tail_rejected(&["501"], origin);
        }
        for origin in ["502", "51", "6", "f"] {
            assert_empty_tail_accepted(&["501"], origin);
        }
    }

    /// The path to a leaf under a branch can be a prefix of the origin, so only the suffix of
    /// the leaf tells whether its key is before the origin.
    #[test]
    fn an_empty_tail_under_a_branch_needs_the_whole_leaf_key_before_the_origin() {
        // The root is a branch, and the leaf is its last child.
        for origin in ["5", "50", "57", "58"] {
            assert_empty_tail_rejected(&["1", "58"], origin);
        }
        for origin in ["581", "59", "5f", "6"] {
            assert_empty_tail_accepted(&["1", "58"], origin);
        }
        // The root is an extension, and the branch under it holds the leaf.
        for origin in ["ab5", "ab57", "ab58"] {
            assert_empty_tail_rejected(&["ab1", "ab58"], origin);
        }
        for origin in ["ab581", "ab59", "ab6", "ac"] {
            assert_empty_tail_accepted(&["ab1", "ab58"], origin);
        }
    }

    /// A key past the origin that is not on the path to it also leaves the range occupied:
    /// another child of a branch, or what an extension leads to.
    #[test]
    fn an_empty_tail_is_rejected_for_a_key_off_the_path_to_the_origin() {
        assert_empty_tail_rejected(&["1", "58", "9"], "5f");
        assert_empty_tail_rejected(&["58", "59"], "1");
        assert_empty_tail_rejected(&["1", "5a1", "5a2"], "59");
        assert_empty_tail_accepted(&["1", "5a1", "5a2"], "5b");
    }

    /// A range served with keys cannot leave out a leaf between the origin and its first key,
    /// even when the path to that leaf is a prefix of the origin. A leaf before the origin is
    /// not part of the range.
    #[test]
    fn a_range_that_omits_the_leaf_after_the_origin_is_rejected() {
        let result = verify(&["1f", "2"], "11", &["2"]);
        assert!(matches!(result, Err(TrieError::Verify(_))), "{result:?}");
        assert!(matches!(
            verify(&["1f", "2"], "11", &["1f", "2"]),
            Ok(false)
        ));
        assert!(matches!(verify(&["11", "2"], "1f", &["2"]), Ok(false)));
        assert!(matches!(verify(&["11", "2", "3"], "1f", &["2"]), Ok(true)));
    }

    /// The only key of a trie is served from any origin up to it, the key itself included.
    #[test]
    fn the_key_of_a_single_leaf_trie_is_served_from_its_own_hash() {
        for origin in ["0", "50", "501"] {
            assert!(matches!(verify(&["501"], origin, &["501"]), Ok(false)));
        }
    }
}
