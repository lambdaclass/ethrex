#![expect(clippy::unnecessary_to_owned, clippy::useless_vec)]
use ethereum_types::H256;
use ethrex_crypto::NativeCrypto;
use ethrex_trie::{Trie, TrieError, verify_range, verify_range_with_nodes};
use proptest::collection::{btree_set, vec};
use proptest::prelude::{Strategy, any};
use proptest::{bool, proptest};
use std::str::FromStr;

#[test]
fn verify_range_proof_of_absence() {
    let mut trie = Trie::new_temp();
    trie.insert(vec![0x00, 0x01], vec![0x00]).unwrap();
    trie.insert(vec![0x00, 0x02], vec![0x00]).unwrap();
    trie.insert(vec![0x01; 32], vec![0x00]).unwrap();

    // Obtain a proof of absence for a node that will return a branch completely outside the
    // path of the first available key.
    let mut proof = trie.get_proof(&vec![0x00, 0xFF]).unwrap();
    proof.extend(trie.get_proof(&vec![0x01; 32]).unwrap());

    let root = trie.hash_no_commit(&NativeCrypto);
    let keys = &[H256([0x01u8; 32])];
    let values = &[vec![0x00u8]];

    let mut first_key = H256([0xFF; 32]);
    first_key.0[0] = 0;

    let fetch_more = verify_range(root, &first_key, keys, values, &proof).unwrap();
    assert!(!fetch_more);
}

/// A trie with the keys 25-100, written as i -> [i;32]
fn trie_with_repeated_byte_keys() -> (Trie, H256) {
    let mut trie = Trie::new_temp();
    for k in 25..100_u8 {
        trie.insert([k; 32].to_vec(), [k; 32].to_vec()).unwrap()
    }
    let root = trie.hash(&NativeCrypto).unwrap();
    (trie, root)
}

fn repeated_byte_range(range: std::ops::Range<u8>) -> (Vec<H256>, Vec<Vec<u8>>) {
    (
        range.clone().map(|i| H256([i; 32])).collect(),
        range.map(|i| [i; 32].to_vec()).collect(),
    )
}

#[test]
fn verify_range_rejects_key_before_left_bound() {
    let (trie, root) = trie_with_repeated_byte_keys();
    // The left bound lies just after key 40, which the trie holds, so its proof of absence
    // ends at the leaf of key 40
    let mut left_bound = H256([40; 32]);
    left_bound.0[31] = 41;
    let mut proof = trie.get_proof(&left_bound.0.to_vec()).unwrap();
    proof.extend(trie.get_proof(&[75; 32].to_vec()).unwrap());
    // The range starts at key 40, before the left bound
    let (keys, values) = repeated_byte_range(40..76);
    assert!(verify_range(root, &left_bound, &keys, &values, &proof).is_err());
    // The same range without key 40 starts after the left bound
    assert!(verify_range(root, &left_bound, &keys[1..], &values[1..], &proof).unwrap());
}

#[test]
fn verify_range_without_proof_rejects_key_before_left_bound() {
    let (_, root) = trie_with_repeated_byte_keys();
    // An answer without a proof holds every key of the trie
    let (keys, values) = repeated_byte_range(25..100);
    // The trie matches the root, but its first key, 25, lies before the left bound
    let left_bound = H256([26; 32]);
    assert!(verify_range(root, &left_bound, &keys, &values, &[]).is_err());
    assert!(verify_range_with_nodes(root, &left_bound, &keys, &values, &[]).is_err());
    // From a left bound at or before the first key, the same answer is accepted
    for left_bound in [H256([25; 32]), H256::zero()] {
        assert!(!verify_range(root, &left_bound, &keys, &values, &[]).unwrap());
        let (more, nodes) =
            verify_range_with_nodes(root, &left_bound, &keys, &values, &[]).unwrap();
        assert!(!more);
        assert!(!nodes.is_empty());
    }
}

/// A trie with two keys under 0x10.., which share all but the last nibble, and one key at 0x20..
fn trie_with_a_deep_pair() -> (Trie, H256, [H256; 3]) {
    let mut key_a = H256([0x10; 32]);
    key_a.0[31] = 0x01;
    let mut key_b = H256([0x10; 32]);
    key_b.0[31] = 0x05;
    let keys = [key_a, key_b, H256([0x20; 32])];
    let mut trie = Trie::new_temp();
    for key in keys {
        trie.insert(key.0.to_vec(), vec![0x42; 40]).unwrap();
    }
    let root = trie.hash_no_commit(&NativeCrypto);
    (trie, root, keys)
}

#[test]
fn verify_range_rejects_keys_missing_before_first_key() {
    let (trie, root, keys) = trie_with_a_deep_pair();
    // The range starts below both keys of the 0x10.. subtree.
    let mut start = H256::zero();
    start.0[0] = 0x10;
    let mut proof = trie.get_proof(&start.0.to_vec()).unwrap();
    proof.extend(trie.get_proof(&keys[2].0.to_vec()).unwrap());

    // A range without one or both of the keys between the start and 0x20.. is rejected.
    let values = vec![vec![0x42; 40]; 3];
    assert!(verify_range(root, &start, &keys[2..], &values[2..], &proof).is_err());
    assert!(verify_range(root, &start, &keys[1..], &values[1..], &proof).is_err());

    // The range with all three keys is accepted.
    assert!(!verify_range(root, &start, &keys, &values, &proof).unwrap());
}

#[test]
fn verify_range_accepts_left_bound_after_every_key_of_a_subtree() {
    let (trie, root, keys) = trie_with_a_deep_pair();
    // The range starts after both keys of the 0x10.. subtree. Its proof walks into the subtree
    // and leaves out the leaves of both keys, which share the path down to their branch node.
    let mut start = H256([0x10; 32]);
    start.0[31] = 0x09;
    let mut proof = trie.get_proof(&start.0.to_vec()).unwrap();
    proof.extend(trie.get_proof(&keys[2].0.to_vec()).unwrap());
    assert!(!verify_range(root, &start, &keys[2..], &[vec![0x42; 40]], &proof).unwrap());
}

#[test]
fn verify_range_rejects_key_inside_a_subtree_before_left_bound() {
    let (trie, root, _) = trie_with_a_deep_pair();
    // Every key of the 0x1.. subtree lies before the start, so the proof stands for the whole
    // subtree with its hash
    let mut start = H256::zero();
    start.0[0] = 0x1F;
    // Made-up keys after the start, inside that subtree
    let keys = [key(0x1F, 0x1F), key(0x1F, 0x20)];
    let mut proof = trie.get_proof(&start.0.to_vec()).unwrap();
    for key in keys {
        proof.extend(trie.get_proof(&key.0.to_vec()).unwrap());
    }
    // The subtree would hold the leaf of the first key, or the extension that both keys share
    for keys in [&keys[..1], &keys[..]] {
        let values = vec![vec![0x42; 40]; keys.len()];
        assert!(matches!(
            verify_range(root, &start, keys, &values, &proof),
            Err(TrieError::Verify(_))
        ));
    }
}

/// Short values make the nodes at the bottom of the trie shorter than a hash, so their parents
/// embed them, and the proof of a key holds the whole subtree of its siblings.
#[test]
fn verify_range_accepts_an_embedded_subtree_right_of_the_range() {
    let key = |tail: [u8; 2]| {
        let mut key = H256([0x20; 32]);
        key.0[30..].copy_from_slice(&tail);
        key
    };
    let keys = [key([0x10, 0x00]), key([0x20, 0x01]), key([0x20, 0x02])];
    let mut trie = Trie::new_temp();
    for key in keys {
        trie.insert(key.0.to_vec(), vec![0x01]).unwrap();
    }
    let root = trie.hash_no_commit(&NativeCrypto);
    let mut proof = trie.get_proof(&H256::zero().0.to_vec()).unwrap();
    proof.extend(trie.get_proof(&keys[0].0.to_vec()).unwrap());
    // The two keys after the range share an extension and a branch, both embedded
    let more = verify_range(root, &H256::zero(), &keys[..1], &[vec![0x01]], &proof).unwrap();
    assert!(more);
}

#[test]
fn verify_range_regular_case_only_branch_nodes() {
    // The trie will have keys and values ranging from 25-100
    // We will prove the range from 50-75
    // Note values are written as hashes in the form i -> [i;32]
    let mut trie = Trie::new_temp();
    for k in 25..100_u8 {
        trie.insert([k; 32].to_vec(), [k; 32].to_vec()).unwrap()
    }
    let mut proof = trie.get_proof(&[50; 32].to_vec()).unwrap();
    proof.extend(trie.get_proof(&[75; 32].to_vec()).unwrap());
    let root = trie.hash(&NativeCrypto).unwrap();
    let keys = (50_u8..=75).map(|i| H256([i; 32])).collect::<Vec<_>>();
    let values = (50_u8..=75).map(|i| [i; 32].to_vec()).collect::<Vec<_>>();
    let fetch_more = verify_range(root, &keys[0], &keys, &values, &proof).unwrap();
    // Our trie contains more elements to the right
    assert!(fetch_more)
}

#[test]
fn verify_range_regular_case() {
    // The account ranges were taken form a hive test state, but artificially modified
    // so that the resulting trie has a wide variety of different nodes (and not only branches)
    let account_addresses: [&str; 26] = [
        "0xaa56789abcde80cde11add7d3447cd4ca93a5f2205d9874261484ae180718bd6",
        "0xaa56789abcdeda9ae19dd26a33bd10bbf825e28b3de84fc8fe1d15a21645067f",
        "0xaa56789abc39a8284ef43790e3a511b2caa50803613c5096bc782e8de08fa4c5",
        "0xaa5678931f4754834b0502de5b0342ceff21cde5bef386a83d2292f4445782c2",
        "0xaa567896492bfe767f3d18be2aab96441c449cd945770ef7ef8555acc505b2e4",
        "0xaa5f478d53bf78add6fa3708d9e061d59bfe14b21329b2a4cf1156d4f81b3d2d",
        "0xaa67c643f67b47cac9efacf6fcf0e4f4e1b273a727ded155db60eb9907939eb6",
        "0xaa04d8eaccf0b942c468074250cbcb625ec5c4688b6b5d17d2a9bdd8dd565d5a",
        "0xaa63e52cda557221b0b66bd7285b043071df4c2ab146260f4e010970f3a0cccf",
        "0xaad9aa4f67f8b24d70a0ffd757e82456d9184113106b7d9e8eb6c3e8a8df27ee",
        "0xaa3df2c3b574026812b154a99b13b626220af85cd01bb1693b1d42591054bce6",
        "0xaa79e46a5ed8a88504ac7d579b12eb346fbe4fd7e281bdd226b891f8abed4789",
        "0xbbf68e241fff876598e8e01cd529bd76416b248caf11e0552047c5f1d516aab6",
        "0xbbf68e241fff876598e8e01cd529c908cdf0d646049b5b83629a70b0117e2957",
        "0xbbf68e241fff876598e8e0180b89744abb96f7af1171ed5f47026bdf01df1874",
        "0xbbf68e241fff876598e8a4cd8e43f08be4715d903a0b1d96b3d9c4e811cbfb33",
        "0xbbf68e241fff8765182a510994e2b54d14b731fac96b9c9ef434bc1924315371",
        "0xbbf68e241fff87655379a3b66c2d8983ba0b2ca87abaf0ca44836b2a06a2b102",
        "0xbbf68e241fffcbcec8301709a7449e2e7371910778df64c89f48507390f2d129",
        "0xbbf68e241ffff228ed3aa7a29644b1915fde9ec22e0433808bf5467d914e7c7a",
        "0xbbf68e24190b881949ec9991e48dec768ccd1980896aefd0d51fd56fd5689790",
        "0xbbf68e2419de0a0cb0ff268c677aba17d39a3190fe15aec0ff7f54184955cba4",
        "0xbbf68e24cc6cbd96c1400150417dd9b30d958c58f63c36230a90a02b076f78b5",
        "0xbbf68e2490f33f1d1ba6d1521a00935630d2c81ab12fa03d4a0f4915033134f3",
        "0xc017b10a7cc3732d729fe1f71ced25e5b7bc73dc62ca61309a8c7e5ac0af2f72",
        "0xc098f06082dc467088ecedb143f9464ebb02f19dc10bd7491b03ba68d751ce45",
    ];
    let mut account_addresses = account_addresses
        .iter()
        .map(|addr| H256::from_str(addr).unwrap())
        .collect::<Vec<_>>();
    account_addresses.sort();
    let trie_values = account_addresses
        .iter()
        .map(|addr| addr.0.to_vec())
        .collect::<Vec<_>>();
    let keys = account_addresses[7..=17].to_vec();
    let values = account_addresses[7..=17]
        .iter()
        .map(|v| v.0.to_vec())
        .collect::<Vec<_>>();
    let mut trie = Trie::new_temp();
    for val in trie_values.iter() {
        trie.insert(val.clone(), val.clone()).unwrap()
    }
    let mut proof = trie.get_proof(&trie_values[7]).unwrap();
    proof.extend(trie.get_proof(&trie_values[17]).unwrap());
    let root = trie.hash(&NativeCrypto).unwrap();
    let fetch_more = verify_range(root, &keys[0], &keys, &values, &proof).unwrap();
    // Our trie contains more elements to the right
    assert!(fetch_more)
}

#[test]
fn test_inlined_outside_right_bound() {
    let storage_root =
        H256::from_str("7e56f63c9dd8c6b1708d26079ff5c538a729a11d3398a0c24fe679b2bd5609b5").unwrap();

    let hashed_keys = vec![
        "2000000000000000000000000000000000000000000000000000000000000000",
        "cf5fef708e5b2031bce48065c29b2550399c1f21e84621770454a2286fbd4446",
    ]
    .into_iter()
    .map(|s| H256::from_str(s).unwrap())
    .collect::<Vec<_>>();
    let proof = vec![
        // root node leading to the cf5f.. branch and the 2000..0000 leaf
        hex::decode("f8518080a051786a8d3bc13523fe2a4a4de42ba891617b2aad3a2da9a0681c6efa2263f434808080808080808080a0f62210bb6894ff56c877f572781fcddb0682669e4e0ffa8e69c309ec83cc176280808080").unwrap(),
        // extension node leading to the cf5f.. branch
        hex::decode("e6841f5fef70a0c6604c42272d88b672f55ba740994b7f87602f849fc650ae5f818189336f8439").unwrap(),
        // branch with cf5f..4446 and cf5f..bd13
        hex::decode("f84d8080808080808080de9c3e5b2031bce48065c29b2550399c1f21e84621770454a2286fbd444601de9c3e0d63e372a3003b4b5ce989b0a8bd5eeaac19e6787d5b0f078fbd130180808080808080").unwrap(),
        // leaf 2000..0000
        hex::decode("e2a0300000000000000000000000000000000000000000000000000000000000000001").unwrap()
    ];
    let start_hash =
        H256::from_str("2000000000000000000000000000000000000000000000000000000000000000").unwrap();
    let encoded_values: Vec<Vec<u8>> = vec![vec![1], vec![1]];

    verify_range(
        storage_root,
        &start_hash,
        &hashed_keys,
        &encoded_values,
        &proof,
    )
    .unwrap();
}

/// A key of 32 bytes: `first` followed by `rest` repeated.
fn key(first: u8, rest: u8) -> H256 {
    let mut key = [rest; 32];
    key[0] = first;
    H256(key)
}

/// A trie with a leaf below 0x10 and a single leaf at 0x15..55, which hangs from the root
/// branch at nibble 1 with the rest of its key compressed into the leaf.
fn trie_with_compressed_leaf() -> (Trie, H256) {
    let mut trie = Trie::new_temp();
    for key in [key(0x05, 0x05), key(0x15, 0x55)] {
        trie.insert(key.0.to_vec(), key.0.to_vec()).unwrap();
    }
    let root = trie.hash(&NativeCrypto).unwrap();
    (trie, root)
}

#[test]
fn verify_range_absence_proof_rejects_compressed_leaf_after_left_bound() {
    let (trie, root) = trie_with_compressed_leaf();
    // The left bound shares nibble 1 with the leaf at 0x15..55, which sorts after it.
    let left_bound = key(0x10, 0x00);
    let proof = trie.get_proof(&left_bound.0.to_vec()).unwrap();
    assert!(verify_range(root, &left_bound, &[], &[], &proof).is_err());
}

#[test]
fn verify_range_absence_proof_accepts_compressed_leaf_before_left_bound() {
    let (trie, root) = trie_with_compressed_leaf();
    // The left bound shares nibble 1 with the leaf at 0x15..55, which sorts before it.
    let left_bound = key(0x18, 0x00);
    let proof = trie.get_proof(&left_bound.0.to_vec()).unwrap();
    let fetch_more = verify_range(root, &left_bound, &[], &[], &proof).unwrap();
    assert!(!fetch_more);
}

/// A trie holding a single key, so its root is a leaf.
fn trie_with_root_leaf(leaf_key: H256) -> (Trie, H256) {
    let mut trie = Trie::new_temp();
    trie.insert(leaf_key.0.to_vec(), leaf_key.0.to_vec())
        .unwrap();
    let root = trie.hash(&NativeCrypto).unwrap();
    (trie, root)
}

#[test]
fn verify_range_absence_proof_rejects_root_leaf_at_or_after_left_bound() {
    let leaf_key = key(0x42, 0x42);
    let (trie, root) = trie_with_root_leaf(leaf_key);
    for left_bound in [leaf_key, key(0x41, 0x00), H256::zero()] {
        let proof = trie.get_proof(&left_bound.0.to_vec()).unwrap();
        assert!(verify_range(root, &left_bound, &[], &[], &proof).is_err());
    }
}

#[test]
fn verify_range_absence_proof_accepts_root_leaf_before_left_bound() {
    let (trie, root) = trie_with_root_leaf(key(0x42, 0x42));
    let left_bound = key(0x43, 0x00);
    let proof = trie.get_proof(&left_bound.0.to_vec()).unwrap();
    let fetch_more = verify_range(root, &left_bound, &[], &[], &proof).unwrap();
    assert!(!fetch_more);
}

#[test]
fn verify_range_one_element_proves_root_leaf() {
    let leaf_key = key(0x42, 0x42);
    let (trie, root) = trie_with_root_leaf(leaf_key);
    let proof = trie.get_proof(&leaf_key.0.to_vec()).unwrap();
    for left_bound in [leaf_key, H256::zero()] {
        let fetch_more = verify_range(
            root,
            &left_bound,
            &[leaf_key],
            &[leaf_key.0.to_vec()],
            &proof,
        )
        .unwrap();
        assert!(!fetch_more);
    }
}

/// Keys that differ in few places, so that tries have long extensions, deep branches and leaves
/// next to each other at every depth.
fn clustered_key() -> impl Strategy<Value = Vec<u8>> {
    let byte = || proptest::sample::select(vec![0x00_u8, 0x01, 0x0f, 0x10, 0x11, 0xff]);
    (byte(), byte(), byte(), byte()).prop_map(|(first, second, before_last, last)| {
        let mut key = vec![0x11; 32];
        key[0] = first;
        key[1] = second;
        key[30] = before_last;
        key[31] = last;
        key
    })
}

// Proptests for verify_range
proptest! {

    // Successful Cases

    #[test]
    // Regular Case: Two Edge Proofs, both keys exist
    fn proptest_verify_range_regular_case(data in btree_set(vec(any::<u8>(), 32), 200), start in 1_usize..=100_usize, end in 101..200_usize) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = data.into_iter().collect::<Vec<_>>()[start..=end].to_vec();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Generate proofs
        let mut proof = trie.get_proof(&values[0]).unwrap();
        proof.extend(trie.get_proof(values.last().unwrap()).unwrap());
        // Verify the range proof
        let fetch_more = verify_range(root, &keys[0], &keys, &values, &proof).unwrap();
        if end == 199 {
            // The last key is at the edge of the trie
            assert!(!fetch_more)
        } else {
            // Our trie contains more elements to the right
            assert!(fetch_more)
        }
    }

    #[test]
    // Two Edge Proofs, first and last keys dont exist
    fn proptest_verify_range_nonexistant_edge_keys(data in btree_set(vec(1..u8::MAX-1, 32), 200), start in 1_usize..=100_usize, end in 101..199_usize) {
        let data = data.into_iter().collect::<Vec<_>>();
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = data[start..=end].to_vec();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Select the first and last keys
        // As we will be using non-existant keys we will choose values that are `just` higer/lower than
        // the first and last values in our key range
        // Skip the test entirely in the unlucky case that the values just next to the edge keys are also part of the trie
        let mut first_key = data[start].clone();
        first_key[31] -=1;
        if first_key == data[start -1] {
            // Skip test
            return Ok(());
        }
        let mut last_key = data[end].clone();
        last_key[31] +=1;
        if last_key == data[end +1] {
            // Skip test
            return Ok(());
        }
        // Generate proofs
        let mut proof = trie.get_proof(&first_key).unwrap();
        proof.extend(trie.get_proof(&last_key).unwrap());
        // Verify the range proof
        let fetch_more = verify_range(root, &H256::from_slice(&first_key), &keys, &values, &proof).unwrap();
        // Our trie contains more elements to the right
        assert!(fetch_more)
    }

    #[test]
    // Two Edge Proofs, one key doesn't exist
    fn proptest_verify_range_one_key_doesnt_exist(data in btree_set(vec(1..u8::MAX-1, 32), 200), start in 1_usize..=100_usize, end in 101..199_usize, first_key_exists in bool::ANY) {
        let data = data.into_iter().collect::<Vec<_>>();
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = data[start..=end].to_vec();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Select the first and last keys
        // As we will be using non-existant keys we will choose values that are `just` higer/lower than
        // the first and last values in our key range
        // Skip the test entirely in the unlucky case that the values just next to the edge keys are also part of the trie
        let mut first_key = data[start].clone();
        let mut last_key = data[end].clone();
        if first_key_exists {
            last_key[31] +=1;
            if last_key == data[end +1] {
                // Skip test
                return Ok(());
            }
        } else {
            first_key[31] -=1;
            if first_key == data[start -1] {
                // Skip test
                return Ok(());
            }
        }
        // Generate proofs
        let mut proof = trie.get_proof(&first_key).unwrap();
        proof.extend(trie.get_proof(&last_key).unwrap());
        // Verify the range proof
        let fetch_more = verify_range(root, &H256::from_slice(&first_key), &keys, &values, &proof).unwrap();
        // Our trie contains more elements to the right
        assert!(fetch_more)
    }

    #[test]
    // Special Case: Range contains all the leafs in the trie, no proofs
    fn proptest_verify_range_full_leafset(data in btree_set(vec(any::<u8>(), 32), 100..200)) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = data.into_iter().collect::<Vec<_>>();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // The keyset contains the entire trie so we don't need edge proofs
        let proof = vec![];
        // Verify the range proof
        let fetch_more = verify_range(root, &keys[0], &keys, &values, &proof).unwrap();
        // Our range is the full leafset, there shouldn't be more values left in the trie
        assert!(!fetch_more)
    }

    #[test]
    // Special Case: No values, one edge proof (of non-existance)
    fn proptest_verify_range_no_values(mut data in btree_set(vec(any::<u8>(), 32), 100..200)) {
        // Remove the last element so we can use it as key for the proof of non-existance
        let last_element = data.pop_last().unwrap();
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Range is empty
        let values = vec![];
        let keys = vec![];
        let first_key = H256::from_slice(&last_element);
        // Generate proof (last element)
        let proof = trie.get_proof(&last_element).unwrap();
        // Verify the range proof
        let fetch_more = verify_range(root, &first_key, &keys, &values, &proof).unwrap();
        // There are no more elements to the right of the range
        assert!(!fetch_more)
    }

    #[test]
    // Special Case: One element range
    fn proptest_verify_range_one_element(data in btree_set(vec(any::<u8>(), 32), 200), start in 0_usize..200_usize) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = vec![data.iter().collect::<Vec<_>>()[start].clone()];
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Generate proofs
        let proof = trie.get_proof(&values[0]).unwrap();
        // Verify the range proof
        let fetch_more = verify_range(root, &keys[0], &keys, &values, &proof).unwrap();
        if start == 199 {
            // The last key is at the edge of the trie
            assert!(!fetch_more)
        } else {
            // Our trie contains more elements to the right
            assert!(fetch_more)
        }
    }

    #[test]
    // Any left bound and any end, in the trie or not: the honest range is accepted and reports
    // more exactly when a key after it exists. A range with a missing, made-up or changed key is
    // rejected.
    fn proptest_verify_range_clustered_keys(
        data in btree_set(clustered_key(), 1..24),
        left_bound in clustered_key(),
        len in 0_usize..24,
        target in any::<usize>(),
        made_up_key in clustered_key(),
        value_len in proptest::sample::select(vec![1_usize, 40]),
    ) {
        let value = |key: &[u8]| key.iter().rev().cycle().take(value_len).map(|b| b | 1).collect::<Vec<_>>();
        let mut trie = Trie::new_temp();
        for key in data.iter() {
            trie.insert(key.clone(), value(key)).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        let after_bound = data.range(left_bound.clone()..).cloned().collect::<Vec<_>>();
        let range = after_bound.iter().take(len.max(1)).cloned().collect::<Vec<_>>();
        let mut proof = trie.get_proof(&left_bound).unwrap();
        if let Some(last) = range.last() {
            proof.extend(trie.get_proof(last).unwrap());
        }
        let left_bound = H256::from_slice(&left_bound);
        let verify = |range: &[(Vec<u8>, Vec<u8>)]| {
            let keys = range.iter().map(|(key, _)| H256::from_slice(key)).collect::<Vec<_>>();
            let values = range.iter().map(|(_, value)| value.clone()).collect::<Vec<_>>();
            verify_range(root, &left_bound, &keys, &values, &proof)
        };
        let honest = range.iter().map(|key| (key.clone(), value(key))).collect::<Vec<_>>();
        assert_eq!(verify(&honest).unwrap(), after_bound.len() > range.len());

        if !honest.is_empty() {
            let target = target % honest.len();
            // Without its last key, the range only ends earlier
            if honest.len() == 1 || target + 1 < honest.len() {
                let mut missing = honest.clone();
                missing.remove(target);
                assert!(verify(&missing).is_err());
            }
            let mut changed = honest.clone();
            changed[target].1[0] ^= 0x02;
            assert!(verify(&changed).is_err());
        }
        if !data.contains(&made_up_key) {
            let mut forged = honest;
            forged.push((made_up_key.clone(), value(&made_up_key)));
            forged.sort();
            assert!(verify(&forged).is_err());
        }
    }

    #[test]
    // Special Case: No values, one edge proof at any left bound: it proves the absence exactly
    // when no key is at or after the left bound
    fn proptest_verify_range_no_values_any_left_bound(data in btree_set(vec(any::<u8>(), 32), 1..50), left_bound in vec(any::<u8>(), 32)) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        let proof = trie.get_proof(&left_bound).unwrap();
        let result = verify_range(root, &H256::from_slice(&left_bound), &[], &[], &proof);
        if data.range(left_bound..).next().is_some() {
            assert!(result.is_err());
        } else {
            assert!(!result.unwrap());
        }
    }

    #[test]
    // Special Case: No values, one edge proof next to the last key, sharing all but its last
    // byte: it proves the absence exactly when the left bound is after the last key
    fn proptest_verify_range_no_values_next_to_last_key(data in btree_set(vec(any::<u8>(), 32), 1..200), after_last_key in bool::ANY) {
        let mut left_bound = data.last().unwrap().clone();
        if after_last_key {
            if left_bound[31] == u8::MAX {
                // Skip test
                return Ok(());
            }
            left_bound[31] += 1;
        } else {
            if left_bound[31] == 0 {
                // Skip test
                return Ok(());
            }
            left_bound[31] -= 1;
        }
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        let proof = trie.get_proof(&left_bound).unwrap();
        let result = verify_range(root, &H256::from_slice(&left_bound), &[], &[], &proof);
        if after_last_key {
            assert!(!result.unwrap());
        } else {
            assert!(result.is_err());
        }
    }

    #[test]
    // Ranges of small tries, down to a single leaf at the root: more is reported exactly when
    // a key after the range exists
    fn proptest_verify_range_small_trie(data in btree_set(vec(any::<u8>(), 32), 1..8), start in any::<usize>(), len in any::<usize>()) {
        let data = data.into_iter().collect::<Vec<_>>();
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let start = start % data.len();
        let end = start + len % (data.len() - start);
        let values = data[start..=end].to_vec();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Generate proofs
        let mut proof = trie.get_proof(&values[0]).unwrap();
        proof.extend(trie.get_proof(values.last().unwrap()).unwrap());
        // Verify the range proof
        let fetch_more = verify_range(root, &keys[0], &keys, &values, &proof).unwrap();
        assert_eq!(fetch_more, end < data.len() - 1);
    }

// Unsuccesful Cases

    #[test]
    // Regular Case: Only one edge proof, both keys exist
    fn proptest_verify_range_regular_case_only_one_edge_proof(data in btree_set(vec(any::<u8>(), 32), 200), start in 1_usize..=100_usize, end in 101..200_usize) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = data.into_iter().collect::<Vec<_>>()[start..=end].to_vec();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Generate proofs (only prove first key)
        let proof = trie.get_proof(&values[0]).unwrap();
        // Verify the range proof
        assert!(verify_range(root, &keys[0], &keys, &values, &proof).is_err());
    }

    #[test]
    // Regular Case: Two Edge Proofs, both keys exist, but there is a missing node in the proof
    fn proptest_verify_range_regular_case_gap_in_proof(data in btree_set(vec(any::<u8>(), 32), 200), start in 1_usize..=100_usize, end in 101..200_usize) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = data.into_iter().collect::<Vec<_>>()[start..=end].to_vec();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Generate proofs
        let mut proof = trie.get_proof(&values[0]).unwrap();
        proof.extend(trie.get_proof(values.last().unwrap()).unwrap());
        // Remove the last node of the second proof (to make sure we don't remove a node that is also part of the first proof)
        proof.pop();
        // Verify the range proof
        assert!(verify_range(root, &keys[0], &keys, &values, &proof).is_err());
    }

    #[test]
    // Regular Case: Two Edge Proofs, both keys exist, but there is a missing node in the proof
    fn proptest_verify_range_regular_case_gap_in_middle_of_proof(data in btree_set(vec(any::<u8>(), 32), 200), start in 1_usize..=100_usize, end in 101..200_usize) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = data.into_iter().collect::<Vec<_>>()[start..=end].to_vec();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Generate proofs
        let mut proof = trie.get_proof(&values[0]).unwrap();
        let mut second_proof = trie.get_proof(&values[0]).unwrap();
        proof.extend(trie.get_proof(values.last().unwrap()).unwrap());
        // Remove the middle node of the second proof
        let gap_idx = second_proof.len() / 2;
        let removed = second_proof.remove(gap_idx);
        // Remove the node from the first proof if it is also there
        proof.retain(|n| n != &removed);
        proof.extend(second_proof);
        // Verify the range proof
        assert!(verify_range(root, &keys[0], &keys, &values, &proof).is_err());
    }

    #[test]
    // Regular Case: No proofs both keys exist
    fn proptest_verify_range_regular_case_no_proofs(data in btree_set(vec(any::<u8>(), 32), 200), start in 1_usize..=100_usize, end in 101..200_usize) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = data.into_iter().collect::<Vec<_>>()[start..=end].to_vec();
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Dont generate proof
        let proof = vec![];
        // Verify the range proof
        assert!(verify_range(root, &keys[0], &keys, &values, &proof).is_err());
    }

    #[test]
    // Special Case: No values, one edge proof (of existance)
    fn proptest_verify_range_no_values_proof_of_existance(data in btree_set(vec(any::<u8>(), 32), 100..200)) {
        // Fetch the last element so we can use it as key for the proof
        let last_element = data.last().unwrap();
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Range is empty
        let values = vec![];
        let keys = vec![];
        let first_key = H256::from_slice(last_element);
        // Generate proof (last element)
        let proof = trie.get_proof(last_element).unwrap();
        // Verify the range proof
        assert!(verify_range(root, &first_key, &keys, &values, &proof).is_err());
    }

    #[test]
    // Special Case: One element range (but the proof is of nonexistance)
    fn proptest_verify_range_one_element_bad_proof(data in btree_set(vec(any::<u8>(), 32), 200), start in 0_usize..200_usize) {
        // Build trie
        let mut trie = Trie::new_temp();
        for val in data.iter() {
            trie.insert(val.clone(), val.clone()).unwrap()
        }
        let root = trie.hash(&NativeCrypto).unwrap();
        // Select range to prove
        let values = vec![data.iter().collect::<Vec<_>>()[start].clone()];
        let keys = values.iter().map(|a| H256::from_slice(a)).collect::<Vec<_>>();
        // Remove the value to generate a proof of non-existance
        trie.remove(&values[0]).unwrap();
        // Generate proofs
        let proof = trie.get_proof(&values[0]).unwrap();
        // Verify the range proof
        assert!(verify_range(root, &keys[0], &keys, &values, &proof).is_err());
    }
}
