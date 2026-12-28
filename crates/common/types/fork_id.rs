use std::fmt;

use crc32fast::Hasher;
use ethrex_rlp::{
    decode::RLPDecode,
    encode::RLPEncode,
    error::RLPDecodeError,
    structs::{Decoder, Encoder},
};

use ethereum_types::H32;
use serde::{Deserialize, Serialize};
use tracing::debug;

use super::{BlockHash, BlockHeader, BlockNumber, ChainConfig};

// See https://github.com/ethereum/go-ethereum/blob/530adfc8e3ef9c8b6356facecdec10b30fb81d7d/core/forkid/forkid.go#L51
const TIMESTAMP_THRESHOLD: u64 = 1438269973;

#[derive(Clone, Debug, PartialEq, Default, Eq, Serialize, Deserialize)]
pub struct ForkId {
    pub fork_hash: H32,
    pub fork_next: BlockNumber,
}

impl fmt::Display for ForkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.fork_hash, self.fork_next)
    }
}

impl ForkId {
    pub fn new(
        chain_config: ChainConfig,
        genesis_header: BlockHeader,
        head_timestamp: u64,
        head_block_number: u64,
    ) -> Self {
        let genesis_hash = genesis_header.hash();
        let (block_number_based_forks, timestamp_based_forks) =
            chain_config.gather_forks(genesis_header);

        let mut fork_next;
        let mut hasher = Hasher::new();
        // Calculate the starting checksum from the genesis hash
        hasher.update(genesis_hash.as_bytes());

        // Update the checksum with the block number based forks
        fork_next = update_checksum(block_number_based_forks, &mut hasher, head_block_number);
        if fork_next > 0 {
            let fork_hash = H32::from_slice(&hasher.finalize().to_be_bytes());
            return Self {
                fork_hash,
                fork_next,
            };
        }
        // Update the checksum with the timestamp based forks
        fork_next = update_checksum(timestamp_based_forks, &mut hasher, head_timestamp);

        let fork_hash = hasher.finalize();
        let fork_hash = H32::from_slice(&fork_hash.to_be_bytes());
        Self {
            fork_hash,
            fork_next,
        }
    }

    // See https://eips.ethereum.org/EIPS/eip-2124#validation-rules.
    pub fn is_valid(
        &self,
        remote: Self,
        latest_block_number: u64,
        head_timestamp: u64,
        chain_config: ChainConfig,
        genesis_header: BlockHeader,
    ) -> bool {
        let genesis_hash = genesis_header.hash();
        let (block_number_based_forks, timestamp_based_forks) =
            chain_config.gather_forks(genesis_header);

        if remote.fork_hash == self.fork_hash {
            // validation rule #1: the remote must not announce a fork that already passed
            // locally. FORK_NEXT carries no unit, so the local fork progression picks the head
            // it is compared with. Every fork by block precedes every fork by timestamp
            // (EIP-6122). While a fork by block is still ahead, or no fork by timestamp is
            // scheduled, the head is the block number, and a FORK_NEXT above the threshold may
            // also be a timestamp. Once every fork by block has passed, the head is the
            // timestamp, and a FORK_NEXT that is a block number has passed as well.
            let next = remote.fork_next;
            let in_block_phase = timestamp_based_forks.is_empty()
                || block_number_based_forks
                    .iter()
                    .any(|&fork| latest_block_number < fork);
            let head = if in_block_phase {
                latest_block_number
            } else {
                head_timestamp
            };
            let passed = next != 0
                && (next <= head || (next > TIMESTAMP_THRESHOLD && next <= head_timestamp));
            if passed {
                debug!("Future fork already passed locally.");
                return false;
            }
            return true;
        }

        let forks = [block_number_based_forks, timestamp_based_forks].concat();
        let valid_combinations = get_all_fork_id_combinations(forks, genesis_hash);

        let mut is_subset = true;

        for (fork_hash, fork_next) in valid_combinations {
            if is_subset {
                // The remote hash is a subset of the local past forks (rule #2)
                if remote.fork_hash == fork_hash && remote.fork_next == fork_next {
                    return true;
                }
            } else {
                // The remote hash is a superset of the local past forks (rule #3)
                if remote.fork_hash == fork_hash {
                    return true;
                }
            }
            if fork_hash == self.fork_hash {
                // From this point on, if we have a match, it means the remote fork hash
                // is a superset of our local past forks.
                is_subset = false;
            }
        }
        // rule #4
        debug!("Local or remote needs software update.");
        false
    }
}

/// The fork hash before each fork, with that fork's activation, then the fork hash after the
/// last one with 0.
///
/// `forks` holds the activations by block, then those by timestamp, each without repeats
/// (`ChainConfig::gather_forks`). The two units are never compared: a block number and a
/// timestamp of the same value are two forks, and `ForkId::new` folds both in.
fn get_all_fork_id_combinations(forks: Vec<u64>, genesis_hash: BlockHash) -> Vec<(H32, u64)> {
    let mut combinations = vec![];

    let mut hasher = Hasher::new();
    hasher.update(genesis_hash.as_bytes());
    for activation in forks {
        combinations.push((
            H32::from_slice(&hasher.clone().finalize().to_be_bytes()),
            activation,
        ));
        hasher.update(&activation.to_be_bytes());
    }
    combinations.push((H32::from_slice(&hasher.finalize().to_be_bytes()), 0));
    combinations
}

fn update_checksum(forks: Vec<u64>, hasher: &mut Hasher, head: u64) -> u64 {
    let mut last_included = 0;

    for activation in forks {
        if activation <= head {
            if activation != last_included {
                hasher.update(&activation.to_be_bytes());
                last_included = activation;
            }
        } else {
            // fork_next found
            return activation;
        }
    }
    0
}

impl RLPEncode for ForkId {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.fork_hash)
            .encode_field(&self.fork_next)
            .finish();
    }
}

impl RLPDecode for ForkId {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (fork_hash, decoder) = decoder.decode_field("forkHash")?;
        let (fork_next, decoder) = decoder.decode_field("forkNext")?;
        let remaining = decoder.finish()?;
        let fork_id = ForkId {
            fork_hash,
            fork_next,
        };
        Ok((fork_id, remaining))
    }
}

#[cfg(test)]
mod tests {

    use std::{io::BufReader, str::FromStr};

    use hex_literal::hex;

    use crate::types::Genesis;

    use super::*;

    #[test]
    fn encode_fork_id() {
        let fork = ForkId {
            fork_hash: H32::zero(),
            fork_next: 0,
        };
        let expected = hex!("c6840000000080");
        assert_eq!(fork.encode_to_vec(), expected);
    }
    #[test]
    fn encode_fork_id2() {
        let fork = ForkId {
            fork_hash: H32::from_str("0xdeadbeef").unwrap(),
            fork_next: u64::from_str_radix("baddcafe", 16).unwrap(),
        };
        let expected = hex!("ca84deadbeef84baddcafe");
        assert_eq!(fork.encode_to_vec(), expected);
    }
    #[test]
    fn encode_fork_id3() {
        let fork = ForkId {
            fork_hash: H32::from_low_u64_le(u32::MAX.into()),
            fork_next: u64::MAX,
        };
        let expected = hex!("ce84ffffffff88ffffffffffffffff");
        assert_eq!(fork.encode_to_vec(), expected);
    }

    struct TestCase {
        head: u64,
        time: u64,
        fork_id: ForkId,
        is_valid: bool,
    }

    fn assert_test_cases(
        test_cases: Vec<TestCase>,
        chain_config: ChainConfig,
        genesis_header: BlockHeader,
    ) {
        for test_case in test_cases {
            let fork_id = ForkId::new(
                chain_config,
                genesis_header.clone(),
                test_case.time,
                test_case.head,
            );
            assert_eq!(
                fork_id.is_valid(
                    test_case.fork_id,
                    test_case.head,
                    test_case.time,
                    chain_config,
                    genesis_header.clone()
                ),
                test_case.is_valid
            )
        }
    }

    #[test]
    fn hoodi_test_cases() {
        let genesis_file = std::fs::File::open("../../cmd/ethrex/networks/hoodi/genesis.json")
            .expect("Failed to open genesis file");
        let genesis_reader = BufReader::new(genesis_file);
        let genesis: Genesis =
            serde_json::from_reader(genesis_reader).expect("Failed to read genesis file");
        let genesis_header = genesis.get_block().header;
        // See https://github.com/ethereum/go-ethereum/blob/444a6d007a08bddcec0b68b60ab507ea8bc1d078/core/forkid/forkid_test.go#L100
        let test_cases: Vec<TestCase> = vec![
            TestCase {
                head: 123,
                time: 0,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xbef71d30").unwrap(),
                    fork_next: 1742999832,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1742999831,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xbef71d30").unwrap(),
                    fork_next: 1742999832,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1742999832,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x0929e24e").unwrap(),
                    fork_next: 1761677592,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1761677591,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x0929e24e").unwrap(),
                    fork_next: 1761677592,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1761677592,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xe7e0e7ff").unwrap(),
                    fork_next: 1762365720,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1762365719,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xe7e0e7ff").unwrap(),
                    fork_next: 1762365720,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1762365720,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x3893353e").unwrap(),
                    fork_next: 1762955544,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1762955543,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x3893353e").unwrap(),
                    fork_next: 1762955544,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1762955544,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x23aa1351").unwrap(),
                    fork_next: 1797361944,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1797361943,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x23aa1351").unwrap(),
                    fork_next: 1797361944,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 1797361944,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x3ae0b2e6").unwrap(),
                    fork_next: 0,
                },
                is_valid: true,
            },
            TestCase {
                head: 123,
                time: 2740434112,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x3ae0b2e6").unwrap(),
                    fork_next: 0,
                },
                is_valid: true,
            },
        ];
        assert_test_cases(test_cases, genesis.config, genesis_header);
    }

    fn get_sepolia_genesis() -> (Genesis, BlockHeader) {
        let genesis_file = std::fs::File::open("../../cmd/ethrex/networks/sepolia/genesis.json")
            .expect("Failed to open genesis file");
        let genesis_reader = BufReader::new(genesis_file);
        let genesis: Genesis =
            serde_json::from_reader(genesis_reader).expect("Failed to read genesis file");
        let genesis_header = genesis.get_block().header;
        (genesis, genesis_header)
    }
    #[test]
    fn sepolia_test_cases() {
        let (genesis, genesis_hash) = get_sepolia_genesis();
        // See https://github.com/ethereum/go-ethereum/blob/444a6d007a08bddcec0b68b60ab507ea8bc1d078/core/forkid/forkid_test.go#L83
        let test_cases: Vec<TestCase> = vec![
            TestCase {
                head: 0,
                time: 0,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xfe3366e7").unwrap(),
                    fork_next: 1735371,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735370,
                time: 0,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xfe3366e7").unwrap(),
                    fork_next: 1735371,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735371,
                time: 0,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xb96cbd13").unwrap(),
                    fork_next: 1677557088,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1677557087,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xb96cbd13").unwrap(),
                    fork_next: 1677557088,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1677557088,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xf7f9bc08").unwrap(),
                    fork_next: 1706655072,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1706655071,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xf7f9bc08").unwrap(),
                    fork_next: 1706655072,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1706655072,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x88cf81d9").unwrap(),
                    fork_next: 1741159776,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1741159775,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x88cf81d9").unwrap(),
                    fork_next: 1741159776,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1741159776,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xed88b5fd").unwrap(),
                    fork_next: 1760427360,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1760427359,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xed88b5fd").unwrap(),
                    fork_next: 1760427360,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1760427360,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xe2ae4999").unwrap(),
                    fork_next: 1761017184,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1761017183,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0xe2ae4999").unwrap(),
                    fork_next: 1761017184,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1761017184,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x56078a1e").unwrap(),
                    fork_next: 1761607008,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1761607007,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x56078a1e").unwrap(),
                    fork_next: 1761607008,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1761607008,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x268956b6").unwrap(),
                    fork_next: 1791294816,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1791294815,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x268956b6").unwrap(),
                    fork_next: 1791294816,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 1791294816,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x6c1d9423").unwrap(),
                    fork_next: 0,
                },
                is_valid: true,
            },
            TestCase {
                head: 1735372,
                time: 2741159776,
                fork_id: ForkId {
                    fork_hash: H32::from_str("0x6c1d9423").unwrap(),
                    fork_next: 0,
                },
                is_valid: true,
            },
        ];
        assert_test_cases(test_cases, genesis.config, genesis_hash);
    }

    #[test]
    fn mainnet_test_cases() {
        let genesis_file = std::fs::File::open("../../cmd/ethrex/networks/mainnet/genesis.json")
            .expect("Failed to open genesis file");
        let genesis_reader = BufReader::new(genesis_file);
        let genesis: Genesis =
            serde_json::from_reader(genesis_reader).expect("Failed to read genesis file");
        let genesis_header = genesis.get_block().header;
        // (head, time, fork hash, fork next). Up to BPO2, see
        // https://github.com/ethereum/go-ethereum/blob/30fb5148b2290869cc6f4bdc1a394b22aca85ab9/core/forkid/forkid_test.go#L48
        // Amsterdam at 1800974423 (eth-clients/mainnet#20): CRC32 continued
        // from BPO2's 0x07c9462e over the big-endian timestamp.
        let rows: [(u64, u64, &str, u64); 41] = [
            (0, 0, "0xfc64ec04", 1150000),                    // Unsynced
            (1149999, 0, "0xfc64ec04", 1150000),              // Last Frontier block
            (1150000, 0, "0x97c2c34c", 1920000),              // First Homestead block
            (1919999, 0, "0x97c2c34c", 1920000),              // Last Homestead block
            (1920000, 0, "0x91d1f948", 2463000),              // First DAO block
            (2462999, 0, "0x91d1f948", 2463000),              // Last DAO block
            (2463000, 0, "0x7a64da13", 2675000),              // First Tangerine block
            (2674999, 0, "0x7a64da13", 2675000),              // Last Tangerine block
            (2675000, 0, "0x3edd5b10", 4370000),              // First Spurious block
            (4369999, 0, "0x3edd5b10", 4370000),              // Last Spurious block
            (4370000, 0, "0xa00bc324", 7280000),              // First Byzantium block
            (7279999, 0, "0xa00bc324", 7280000),              // Last Byzantium block
            (7280000, 0, "0x668db0af", 9069000), // First Constantinople/Petersburg block
            (9068999, 0, "0x668db0af", 9069000), // Last Petersburg block
            (9069000, 0, "0x879d6e30", 9200000), // First Istanbul block
            (9199999, 0, "0x879d6e30", 9200000), // Last Istanbul block
            (9200000, 0, "0xe029e991", 12244000), // First Muir Glacier block
            (12243999, 0, "0xe029e991", 12244000), // Last Muir Glacier block
            (12244000, 0, "0x0eb440f6", 12965000), // First Berlin block
            (12964999, 0, "0x0eb440f6", 12965000), // Last Berlin block
            (12965000, 0, "0xb715077d", 13773000), // First London block
            (13772999, 0, "0xb715077d", 13773000), // Last London block
            (13773000, 0, "0x20c327fc", 15050000), // First Arrow Glacier block
            (15049999, 0, "0x20c327fc", 15050000), // Last Arrow Glacier block
            (15050000, 0, "0xf0afd0e3", 1681338455), // First Gray Glacier block
            (20000000, 1681338454, "0xf0afd0e3", 1681338455), // Last Gray Glacier block
            (20000000, 1681338455, "0xdce96c2d", 1710338135), // First Shanghai block
            (30000000, 1710338134, "0xdce96c2d", 1710338135), // Last Shanghai block
            (30000000, 1710338135, "0x9f3d2254", 1746612311), // First Cancun block
            (30000000, 1746612310, "0x9f3d2254", 1746612311), // Last Cancun block
            (30000000, 1746612311, "0xc376cf8b", 1764798551), // First Prague block
            (30000000, 1764798550, "0xc376cf8b", 1764798551), // Last Prague block
            (30000000, 1764798551, "0x5167e2a6", 1765290071), // First Osaka block
            (30000000, 1765290070, "0x5167e2a6", 1765290071), // Last Osaka block
            (30000000, 1765290071, "0xcba2a1c0", 1767747671), // First BPO1 block
            (30000000, 1767747670, "0xcba2a1c0", 1767747671), // Last BPO1 block
            (30000000, 1767747671, "0x07c9462e", 1800974423), // First BPO2 block
            (30000000, 1800974422, "0x07c9462e", 1800974423), // Last BPO2 block
            (30000000, 1800974423, "0xb58019c7", 0), // First Amsterdam block
            (50000000, 2000000000, "0xb58019c7", 0), // Future Amsterdam block
            (50000000, 2740434112, "0xb58019c7", 0), // Far future Amsterdam block
        ];
        let test_cases: Vec<TestCase> = rows
            .into_iter()
            .map(|(head, time, fork_hash, fork_next)| TestCase {
                head,
                time,
                fork_id: ForkId {
                    fork_hash: H32::from_str(fork_hash).unwrap(),
                    fork_next,
                },
                is_valid: true,
            })
            .collect();
        // Each row is the fork ID this node advertises at that head and time. `is_valid`
        // alone accepts a wrong local `fork_next` whenever the fork hashes agree.
        for test_case in &test_cases {
            assert_eq!(
                ForkId::new(
                    genesis.config,
                    genesis_header.clone(),
                    test_case.time,
                    test_case.head
                ),
                test_case.fork_id,
                "local fork ID at head {} and time {}",
                test_case.head,
                test_case.time
            );
        }
        assert_test_cases(test_cases, genesis.config, genesis_header);
    }

    #[test]
    fn remote_next_fork_passed_locally() {
        let local_head_block_number = 1000;
        let local_a = ForkId {
            fork_hash: H32::from_str("0x88cf81d9").unwrap(),
            fork_next: 0,
        };
        let local_b = ForkId {
            fork_hash: H32::from_str("0x88cf81d9").unwrap(),
            fork_next: 1500,
        };
        let remote = ForkId {
            fork_hash: H32::from_str("0x88cf81d9").unwrap(),
            fork_next: 100,
        };
        let result_a = local_a.is_valid(
            remote.clone(),
            local_head_block_number,
            0,
            ChainConfig::default(),
            BlockHeader::default(),
        );
        let result_b = local_b.is_valid(
            remote,
            local_head_block_number,
            0,
            ChainConfig::default(),
            BlockHeader::default(),
        );
        assert!(!result_a);
        assert!(!result_b);
    }

    /// Whether a head accepts a remote that shares its fork hash and announces `fork_next`, so
    /// that only rule #1 decides.
    fn accepts_next_fork(
        chain_config: ChainConfig,
        fork_next: u64,
        latest_block_number: u64,
        head_timestamp: u64,
    ) -> bool {
        let genesis_header = BlockHeader::default();
        let local = ForkId::new(
            chain_config,
            genesis_header.clone(),
            head_timestamp,
            latest_block_number,
        );
        let remote = ForkId {
            fork_hash: local.fork_hash,
            fork_next,
        };
        local.is_valid(
            remote,
            latest_block_number,
            head_timestamp,
            chain_config,
            genesis_header,
        )
    }

    /// A chain that never leaves the block phase: no fork by timestamp is scheduled.
    fn block_phase_config() -> ChainConfig {
        ChainConfig::default()
    }

    /// A chain that starts in the timestamp phase: its only fork is a timestamp that no test
    /// head reaches.
    fn timestamp_phase_config() -> ChainConfig {
        ChainConfig {
            shanghai_time: Some(u64::MAX),
            ..Default::default()
        }
    }

    #[test]
    fn sepolia_block_number_fork_is_compared_with_the_head_block_number() {
        let (genesis, genesis_header) = get_sepolia_genesis();
        let genesis_time = genesis_header.timestamp;
        let case = |head, time, fork_next, is_valid| TestCase {
            head,
            time,
            fork_id: ForkId {
                fork_hash: H32::from_str("0xfe3366e7").unwrap(),
                fork_next,
            },
            is_valid,
        };
        // Every head is before the fork at block 1735371, with a timestamp above
        // TIMESTAMP_THRESHOLD, as every Sepolia block has.
        let test_cases = vec![
            // Both sides at genesis.
            case(0, genesis_time, 1_735_371, true),
            case(1_000, genesis_time + 12_000, 100, false),
            case(1_735_370, 1_633_267_481, 1_735_371, true),
            case(1_735_370, 1_633_267_481, 1_735_370, false),
        ];
        assert_test_cases(test_cases, genesis.config, genesis_header);
    }

    /// The same announced block number is still ahead in the block phase and has passed in the
    /// timestamp phase, at the same head timestamp.
    #[test]
    fn sepolia_next_fork_follows_the_phase_transition() {
        let (genesis, genesis_header) = get_sepolia_genesis();
        let shanghai = 1_677_557_088;
        let case = |head, time, fork_hash, fork_next, is_valid| TestCase {
            head,
            time,
            fork_id: ForkId {
                fork_hash: H32::from_str(fork_hash).unwrap(),
                fork_next,
            },
            is_valid,
        };
        let test_cases = vec![
            // One block before the last fork by block.
            case(1_735_370, shanghai - 1, "0xfe3366e7", 2_000_000, true),
            // The last fork by block has passed and Shanghai has not.
            case(1_735_371, shanghai - 1, "0xb96cbd13", 2_000_000, false),
            case(1_735_371, shanghai - 1, "0xb96cbd13", shanghai, true),
            // Shanghai has passed.
            case(1_735_372, shanghai, "0xf7f9bc08", 2_000_000, false),
            case(1_735_372, shanghai, "0xf7f9bc08", 0, true),
            case(1_735_372, shanghai, "0xf7f9bc08", shanghai, false),
            case(1_735_372, shanghai, "0xf7f9bc08", shanghai + 1, true),
            case(1_735_372, shanghai + 1, "0xf7f9bc08", shanghai + 1, false),
        ];
        assert_test_cases(test_cases, genesis.config, genesis_header);
    }

    /// With every earlier fork active at genesis, LStar is the only fork by timestamp left, and
    /// it alone puts the head in the timestamp phase: an announced block number has passed, and
    /// once LStar has, a remote that does not announce it is stale.
    #[test]
    fn lstar_after_a_genesis_on_amsterdam_is_a_fork_by_timestamp() {
        let lstar = 1_900_000_000;
        let config = ChainConfig {
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            osaka_time: Some(0),
            amsterdam_time: Some(0),
            lstar_time: Some(lstar),
            ..Default::default()
        };
        let genesis_header = BlockHeader::default();
        let fork_id = |time| ForkId::new(config, genesis_header.clone(), time, 1_000);
        let before = fork_id(lstar - 1);
        let after = fork_id(lstar);
        assert_eq!(before.fork_next, lstar);
        assert_ne!(before.fork_hash, after.fork_hash);

        assert!(!accepts_next_fork(config, 2_000, 1_000, lstar - 1));
        assert!(accepts_next_fork(config, lstar, 1_000, lstar - 1));
        assert!(!accepts_next_fork(config, lstar, 1_000, lstar));

        let accepts_behind = |fork_next| {
            let remote = ForkId {
                fork_hash: before.fork_hash,
                fork_next,
            };
            after.is_valid(remote, 1_000, lstar, config, genesis_header.clone())
        };
        assert!(accepts_behind(lstar));
        assert!(!accepts_behind(0));
    }

    /// The last fork by block and the first one by timestamp can have the same value. They are
    /// two forks, so a peer between them and a peer after both are on this chain, whichever of
    /// the three the local head is at.
    #[test]
    fn block_and_timestamp_forks_of_the_same_value_are_two_forks() {
        let config = ChainConfig {
            london_block: Some(100),
            shanghai_time: Some(100),
            cancun_time: Some(200),
            ..Default::default()
        };
        let genesis_header = BlockHeader::default();
        // (block number, timestamp): before both forks, between them, and after both.
        let heads = [(50, 50), (100, 60), (150, 150)];
        let fork_ids =
            heads.map(|(head, time)| ForkId::new(config, genesis_header.clone(), time, head));
        assert_eq!(fork_ids.each_ref().map(|id| id.fork_next), [100, 100, 200]);
        for ((head, time), local) in heads.into_iter().zip(&fork_ids) {
            for remote in &fork_ids {
                assert!(
                    local.is_valid(remote.clone(), head, time, config, genesis_header.clone()),
                    "local {local} at block {head} and time {time}, remote {remote}"
                );
            }
        }
    }

    #[test]
    fn block_number_fork_is_accepted_until_the_head_reaches_it() {
        // A mainnet head one block before the fork at block 7280000, and at it.
        let config = block_phase_config();
        assert!(accepts_next_fork(
            config,
            7_280_000,
            7_279_999,
            1_667_999_999
        ));
        assert!(!accepts_next_fork(
            config,
            7_280_000,
            7_280_000,
            1_667_999_999
        ));
    }

    #[test]
    fn matching_hash_compares_a_block_number_fork_under_a_modern_timestamp() {
        let head_block = 20_000_000;
        let head_timestamp = 1_750_000_000;
        // (fork_next, accepted in the block phase, accepted in the timestamp phase)
        for (fork_next, block_phase, timestamp_phase) in [
            (0, true, true), // no fork announced
            (1, false, false),
            (head_block - 1, false, false),
            (head_block, false, false),
            (head_block + 1, true, false),
            (head_timestamp, false, false),
            (head_timestamp + 1, true, true),
        ] {
            for (config, is_valid) in [
                (block_phase_config(), block_phase),
                (timestamp_phase_config(), timestamp_phase),
            ] {
                assert_eq!(
                    accepts_next_fork(config, fork_next, head_block, head_timestamp),
                    is_valid,
                    "fork_next {fork_next}, shanghai {:?}",
                    config.shanghai_time
                );
            }
        }
        // No fork announced is accepted at any head.
        for config in [block_phase_config(), timestamp_phase_config()] {
            assert!(accepts_next_fork(config, 0, 0, 0));
            assert!(accepts_next_fork(config, 0, u64::MAX, u64::MAX));
        }
    }

    #[test]
    fn fork_next_around_the_timestamp_threshold() {
        let below = TIMESTAMP_THRESHOLD - 1;
        let at = TIMESTAMP_THRESHOLD;
        let above = TIMESTAMP_THRESHOLD + 1;
        // (fork_next, head block number, head timestamp, accepted)
        let block_phase = [
            // Up to the threshold, included, only the block number counts.
            (below, 0, 0, true),
            (below, 0, below, true),
            (below, 0, u64::MAX, true),
            (below, below - 1, u64::MAX, true),
            (below, below, 0, false),
            (at, 0, 0, true),
            (at, 0, at, true),
            (at, 0, u64::MAX, true),
            (at, at - 1, u64::MAX, true),
            (at, at, 0, false),
            // Above the threshold, reaching it with either one is enough.
            (above, 0, 0, true),
            (above, 0, at, true),
            (above, 0, above, false),
            (above, 0, u64::MAX, false),
            (above, above - 1, at, true),
            (above, above, 0, false),
            (above, above, above, false),
            // A block number above the threshold is still compared as one.
            (above + 1_000, above + 999, 0, true),
            (above + 1_000, above + 1_000, 0, false),
            (above + 1_000, above + 1_001, at, false),
        ];
        // The threshold changes nothing here: only the timestamp counts, on both sides of it.
        let timestamp_phase = [
            (below, u64::MAX, below - 1, true),
            (below, 0, below, false),
            (at, u64::MAX, at - 1, true),
            (at, 0, at, false),
            (above, u64::MAX, at, true),
            (above, 0, above, false),
        ];
        for (config, cases) in [
            (block_phase_config(), &block_phase[..]),
            (timestamp_phase_config(), &timestamp_phase[..]),
        ] {
            for &(fork_next, head_block, head_timestamp, is_valid) in cases {
                assert_eq!(
                    accepts_next_fork(config, fork_next, head_block, head_timestamp),
                    is_valid,
                    "fork_next {fork_next}, head block {head_block}, head timestamp \
                     {head_timestamp}, shanghai {:?}",
                    config.shanghai_time
                );
            }
        }
    }

    #[test]
    fn timestamp_fork_is_accepted_until_the_head_timestamp_reaches_it() {
        let fork_time = 1_746_612_311;
        let head_block = 22_000_000;
        for config in [block_phase_config(), timestamp_phase_config()] {
            assert!(accepts_next_fork(
                config,
                fork_time,
                head_block,
                fork_time - 1
            ));
            assert!(!accepts_next_fork(config, fork_time, head_block, fork_time));
            assert!(!accepts_next_fork(
                config,
                fork_time,
                head_block,
                fork_time + 1
            ));
        }
    }

    #[test]
    fn different_hash_is_validated_against_the_fork_schedule() {
        let (genesis, genesis_header) = get_sepolia_genesis();
        // The local head is between the forks at 1677557088 and 1706655072.
        let case = |fork_hash, fork_next, is_valid| TestCase {
            head: 4_000_000,
            time: 1_690_000_000,
            fork_id: ForkId {
                fork_hash: H32::from_str(fork_hash).unwrap(),
                fork_next,
            },
            is_valid,
        };
        let test_cases = vec![
            // Rule #2: a past fork hash is valid only with the fork that followed it.
            case("0xfe3366e7", 1_735_371, true),
            case("0xb96cbd13", 1_677_557_088, true),
            case("0xb96cbd13", 0, false),
            case("0xb96cbd13", 1_677_557_089, false),
            // Rule #3: a hash the local node reaches later is valid, whatever it announces.
            case("0x88cf81d9", 1_741_159_776, true),
            case("0x88cf81d9", 0, true),
            case("0xed88b5fd", 1, true),
            // Rule #4: any other hash is not.
            case("0xdeadbeef", 0, false),
            case("0xdeadbeef", 1_706_655_072, false),
        ];
        assert_test_cases(test_cases, genesis.config, genesis_header);
    }

    #[test]
    fn local_needs_software_update() {
        let (genesis, genesis_hash) = get_sepolia_genesis();
        // in this case, we simply cannot build the fork_hash with all our valid combinations.
        let test_cases: Vec<TestCase> = vec![TestCase {
            head: 1735372,
            time: 2706655072,
            fork_id: ForkId {
                fork_hash: H32::random(),
                fork_next: 0,
            },
            is_valid: false,
        }];
        assert_test_cases(test_cases, genesis.config, genesis_hash);
    }

    #[test]
    fn remote_needs_software_update() {
        let (genesis, genesis_hash) = get_sepolia_genesis();
        // local is in Cancun fork.
        let local_time = 1706655072;
        // remote is in Shanghai fork and doesn't know about Cancun.
        let test_cases: Vec<TestCase> = vec![TestCase {
            head: 5443392,
            time: local_time,
            fork_id: ForkId {
                fork_hash: H32::from_str("0xf7f9bc08").unwrap(),
                fork_next: 0,
            },
            is_valid: false,
        }];
        assert_test_cases(test_cases, genesis.config, genesis_hash);
    }
    /// Pin the fork ID ethrex advertises on Sepolia across the Amsterdam boundary.
    ///
    /// `sepolia_test_cases` drives this through `is_valid`, which can also accept a
    /// remote hash by the EIP-2124 subset/superset rules, so on its own it does not
    /// pin the value we put on the wire. Clients compared these by hand ahead of the
    /// fork and geth, reth and nethermind all advertise 0x6c1d9423, so an accidental
    /// change here would partition us from the network rather than fail a test.
    #[test]
    fn sepolia_advertises_amsterdam_fork_id() {
        let (genesis, genesis_header) = get_sepolia_genesis();
        // Any post-Merge head works: Amsterdam is timestamp-based.
        let head = 1_735_372;

        // Before activation the head fork is still BPO2, with Amsterdam announced as
        // the next one so peers can apply validation rule #1.
        let before = ForkId::new(genesis.config, genesis_header.clone(), 1_791_294_815, head);
        assert_eq!(before.fork_hash, H32::from_str("0x268956b6").unwrap());
        assert_eq!(before.fork_next, 1_791_294_816);

        // From activation onwards Amsterdam is the head fork and nothing follows it.
        for time in [1_791_294_816, 2_741_159_776] {
            let at = ForkId::new(genesis.config, genesis_header.clone(), time, head);
            assert_eq!(
                at.fork_hash,
                H32::from_str("0x6c1d9423").unwrap(),
                "fork hash at {time}"
            );
            assert_eq!(at.fork_next, 0, "fork next at {time}");
        }
    }
}
