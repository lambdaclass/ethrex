use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};

use crate::{Nibbles, Node, error::TrieError};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
#[cfg(not(feature = "std"))]
use alloc::vec::Vec;

// `InMemoryTrieDB` is available in both builds. On `std` its map is guarded by
// `std::sync::Mutex`; on `no_std` (the zkVM guest) by `spin::Mutex`, which never
// contends because the guest is single-threaded. Only `from_nodes` stays host-only,
// by design rather than necessity: the guest never builds a trie from a node dump.
#[cfg(feature = "std")]
use crate::Trie;
use ethereum_types::H256;
#[cfg(not(feature = "std"))]
use spin::Mutex;
#[cfg(feature = "std")]
use std::sync::Mutex;

// Nibbles -> encoded node
pub type NodeMap = Arc<Mutex<BTreeMap<Vec<u8>, Vec<u8>>>>;

// Guard returned by locking a `NodeMap`; the backend mutex differs per build.
#[cfg(feature = "std")]
type NodeMapGuard<'a> = std::sync::MutexGuard<'a, BTreeMap<Vec<u8>, Vec<u8>>>;
#[cfg(not(feature = "std"))]
type NodeMapGuard<'a> = spin::MutexGuard<'a, BTreeMap<Vec<u8>, Vec<u8>>>;

pub trait TrieDB: Send + Sync {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError>;
    /// Retrieves multiple values by key.
    /// Returns results in the same order as the input keys.
    /// Backends that support batched reads should override this for better
    /// throughput. Default impl is equivalent to N independent `get` calls.
    fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
        keys.iter().map(|k| self.get(k.clone())).collect()
    }
    /// Resolves and RLP-decodes a trie node at `key` directly into an owned [`Node`].
    ///
    /// Persistent backends override this to decode zero-copy from in-memory layers or pinned
    /// RocksDB slices without cloning an intermediate `Vec<u8>` or allocating a prefixed key.
    fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
        self.get(Nibbles::from_hex(key.to_vec()))?
            .filter(|rlp| !rlp.is_empty())
            .map(|rlp| Node::decode(&rlp).map_err(TrieError::RLPDecode))
            .transpose()
    }
    /// Batched counterpart to [`get_decoded`](Self::get_decoded) used by `Trie::prefetch_sorted`.
    fn multi_get_decoded(&self, keys: &[Nibbles]) -> Vec<Result<Option<Node>, TrieError>> {
        self.multi_get(keys)
            .into_iter()
            .map(|res| {
                res?.filter(|rlp| !rlp.is_empty())
                    .map(|rlp| Node::decode(&rlp).map_err(TrieError::RLPDecode))
                    .transpose()
            })
            .collect()
    }
    /// Borrowed-slice counterpart to [`multi_get_decoded`](Self::multi_get_decoded) so hot
    /// callers (such as [`Trie::prefetch_sorted`](crate::Trie::prefetch_sorted)) avoid
    /// allocating a `Nibbles` per target key.
    fn multi_get_decoded_slices(&self, keys: &[&[u8]]) -> Vec<Result<Option<Node>, TrieError>> {
        let nibbles: Vec<Nibbles> = keys.iter().map(|k| Nibbles::from_slice(k)).collect();
        self.multi_get_decoded(&nibbles)
    }
    /// Returns `true` when this DB inspects the parent's expected `NodeHash::Hashed` on
    /// decoded reads (for example a prewarmed decoded-node handoff). Defaults to `false` so
    /// ordinary backends keep the zero-overhead `multi_get_decoded_slices` path.
    #[inline]
    fn wants_expected_hashes(&self) -> bool {
        false
    }
    /// Like [`get_decoded`](Self::get_decoded), also supplying the parent reference's expected
    /// Keccak hash so an authenticated decoded-node handoff can verify identity before handing
    /// off an owned [`Node`].
    #[inline]
    fn get_decoded_expected(
        &self,
        key: &[u8],
        _expected_hash: H256,
    ) -> Result<Option<Node>, TrieError> {
        self.get_decoded(key)
    }
    /// Batched counterpart to [`get_decoded_expected`](Self::get_decoded_expected) used by
    /// [`Trie::prefetch_sorted`](crate::Trie::prefetch_sorted) when
    /// [`wants_expected_hashes`](Self::wants_expected_hashes) returns `true`.
    fn multi_get_decoded_expected(
        &self,
        keys: &[(Nibbles, H256)],
    ) -> Vec<Result<Option<Node>, TrieError>> {
        let raw_keys: Vec<Nibbles> = keys.iter().map(|(k, _)| k.clone()).collect();
        self.multi_get_decoded(&raw_keys)
    }
    /// Borrowed-slice counterpart to
    /// [`multi_get_decoded_expected`](Self::multi_get_decoded_expected) used by
    /// [`Trie::prefetch_sorted`](crate::Trie::prefetch_sorted).
    fn multi_get_decoded_expected_slices(
        &self,
        keys: &[(&[u8], H256)],
    ) -> Vec<Result<Option<Node>, TrieError>> {
        let nibbles: Vec<(Nibbles, H256)> = keys
            .iter()
            .map(|(k, h)| (Nibbles::from_slice(k), *h))
            .collect();
        self.multi_get_decoded_expected(&nibbles)
    }
    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError>;
    // TODO: replace putbatch with this function.
    fn put_batch_no_alloc(&self, key_values: &[(Nibbles, Node)]) -> Result<(), TrieError> {
        self.put_batch(
            key_values
                .iter()
                .map(|node| (node.0.clone(), node.1.encode_to_vec()))
                .collect(),
        )
    }
    fn put(&self, key: Nibbles, value: Vec<u8>) -> Result<(), TrieError> {
        self.put_batch(vec![(key, value)])
    }
    /// Commits any pending changes to the underlying storage
    /// For read-only or in-memory implementations, this is a no-op
    fn commit(&self) -> Result<(), TrieError> {
        Ok(())
    }

    fn flatkeyvalue_computed(&self, _key: Nibbles) -> bool {
        false
    }

    /// Returns `true` if this DB implementation can ever return `true` from
    /// [`flatkeyvalue_computed`](Self::flatkeyvalue_computed). In-memory / witness
    /// DBs return `false`, allowing `Trie::get`/`insert` to skip `dirty` tracking
    /// and avoid heap-allocating `Nibbles` on every lookup.
    #[inline]
    fn supports_flatkeyvalue(&self) -> bool {
        false
    }
}

// TODO: we should replace this with BackendTrieDB
/// InMemory implementation for the TrieDB trait, with get and put operations.
#[derive(Default)]
pub struct InMemoryTrieDB {
    inner: NodeMap,
    prefix: Option<Nibbles>,
}

impl InMemoryTrieDB {
    pub const fn new(map: NodeMap) -> Self {
        Self {
            inner: map,
            prefix: None,
        }
    }

    pub const fn new_with_prefix(map: NodeMap, prefix: Nibbles) -> Self {
        Self {
            inner: map,
            prefix: Some(prefix),
        }
    }

    pub fn new_empty() -> Self {
        Self {
            inner: Default::default(),
            prefix: None,
        }
    }

    fn apply_prefix(&self, path: Nibbles) -> Nibbles {
        match &self.prefix {
            Some(prefix) => prefix.concat(&path),
            None => path,
        }
    }

    // Locks the inner map, bridging the std (`Result`, poisonable) and spin
    // (infallible, single-threaded guest) `Mutex::lock` APIs.
    fn lock_inner(&self) -> Result<NodeMapGuard<'_>, TrieError> {
        #[cfg(feature = "std")]
        let guard = self.inner.lock().map_err(|_| TrieError::LockError)?;
        #[cfg(not(feature = "std"))]
        let guard = self.inner.lock();
        Ok(guard)
    }

    // Do not remove or make private as we use this in ethrex-replay
    pub fn inner(&self) -> NodeMap {
        Arc::clone(&self.inner)
    }
}

// `from_nodes` is host-only by design: nothing in it requires `std`, but the guest
// never builds a trie from a node dump, so gating it keeps the no_std surface small.
#[cfg(feature = "std")]
impl InMemoryTrieDB {
    // Do not remove or make private as we use this in ethrex-replay
    pub fn from_nodes(
        root_hash: H256,
        state_nodes: &BTreeMap<H256, Node>,
    ) -> Result<Self, TrieError> {
        let mut embedded_root = Trie::get_embedded_root(state_nodes, root_hash)?;
        let mut hashed_nodes = vec![];
        embedded_root.commit(
            Nibbles::default(),
            &mut hashed_nodes,
            &ethrex_crypto::NativeCrypto,
        );

        let hashed_nodes = hashed_nodes
            .into_iter()
            .map(|(k, v)| (k.into_vec(), v))
            .collect();

        let in_memory_trie = Arc::new(Mutex::new(hashed_nodes));
        Ok(Self::new(in_memory_trie))
    }
}

impl TrieDB for InMemoryTrieDB {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        Ok(self
            .lock_inner()?
            .get(self.apply_prefix(key).as_ref())
            .cloned())
    }

    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        let mut db = self.lock_inner()?;

        for (key, value) in key_values {
            let prefixed_key = self.apply_prefix(key);
            db.insert(prefixed_key.into_vec(), value);
        }

        Ok(())
    }
}
