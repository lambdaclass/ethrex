//! The logs a transaction emits (`blocks.py:Log`), LOG0..LOG4 (`vm/instructions/log.py`) and
//! their commitment.
//!
//! The spec gives each frame its own tuple of logs and appends a child's to its parent's on
//! success. Here one buffer holds the transaction's logs in order and a failed frame truncates
//! it back to its length at entry, which leaves the same list. Entries and data are reused
//! across transactions, so a block allocates them once for its largest transaction.
//!
//! EIP-7708 (`vm/__init__.py:emit_transfer_log`), Amsterdam only: a non-zero ETH move between
//! two different addresses inside the EVM logs a `Transfer(address,address,uint256)` from the
//! system address.

use alloc::vec::Vec;

use crypto::Crypto;
use primitives::chunks::Chunks;
use primitives::rlp;
use primitives::{Address, B256, U256};

use crate::fork::Fork;
use crate::interpreter::{Exception, Frame, Halt, Host, OUT_OF_GAS, Step};
use crate::memory;

/// `log_n` with `N` topics: every operand is popped, then 375 gas, 375 a topic, 8 a byte and
/// the expansion are charged, and only then does a static frame halt.
pub(crate) fn log_n<F: Fork, H: Host, const N: usize>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let offset = frame.pop()?;
    let size = frame.pop()?;
    let mut topics = [B256::ZERO; N];
    for topic in topics.iter_mut() {
        *topic = B256(U256(frame.pop()?).to_be_bytes());
    }
    let end = memory::range_end(&offset, &size)?;
    // A nonzero size passed `range_end`, so it fits in 64 bits.
    let size = size[0];
    let cost = F::GAS_LOG
        .saturating_add(F::GAS_LOG_DATA_PER_BYTE.saturating_mul(size))
        .saturating_add(F::GAS_LOG_TOPIC * N as u64);
    frame.charge_with_memory::<F>(cost, end)?;
    if frame.is_static {
        return Err(Halt::Exception(Exception::WriteInStaticContext));
    }
    let data = if end == 0 {
        &[][..]
    } else {
        let start = offset[0] as usize;
        frame
            .memory()
            .get(start..start.saturating_add(size as usize))
            .ok_or(OUT_OF_GAS)?
    };
    host.log(&frame.address, &topics, data);
    frame.pc += 1;
    Ok(())
}

/// `vm/__init__.py:SYSTEM_ADDRESS`, the emitter of transfer logs.
pub const SYSTEM_ADDRESS: Address = Address([
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xfe,
]);

/// `keccak256(b"Transfer(address,address,uint256)")`.
pub const TRANSFER_TOPIC: B256 = B256([
    0xdd, 0xf2, 0x52, 0xad, 0x1b, 0xe2, 0xc8, 0x9b, 0x69, 0xc2, 0xb0, 0x68, 0xfc, 0x37, 0x8d, 0xaa,
    0x95, 0x2b, 0xa7, 0xf1, 0x63, 0xc4, 0xa1, 0x16, 0x28, 0xf5, 0x5a, 0x4d, 0xf5, 0x23, 0xb3, 0xef,
]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    address: Address,
    topics: [B256; 4],
    topic_count: u8,
    data_start: usize,
    data_len: usize,
}

/// One log, read where the buffer holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Log<'a> {
    pub address: Address,
    pub topics: &'a [B256],
    pub data: &'a [u8],
}

#[derive(Default)]
pub struct Logs {
    entries: Chunks<Entry>,
    data: Vec<u8>,
}

impl Logs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.data.clear();
    }

    /// Drops the logs after the first `len`: a failed frame's.
    pub fn truncate(&mut self, len: usize) {
        let mut data_len = self.data.len();
        while self.entries.len() > len {
            match self.entries.pop() {
                Some(entry) => data_len = entry.data_start,
                None => break,
            }
        }
        self.data.truncate(data_len);
    }

    /// Appends a log with at most four topics; later ones are dropped, which no opcode emits.
    pub fn push(&mut self, address: Address, topics: &[B256], data: &[u8]) {
        let mut entry = Entry {
            address,
            topics: [B256::ZERO; 4],
            topic_count: 0,
            data_start: self.data.len(),
            data_len: data.len(),
        };
        for (slot, topic) in entry.topics.iter_mut().zip(topics) {
            *slot = *topic;
            entry.topic_count += 1;
        }
        if self.entries.push(entry).is_some() {
            self.data.extend_from_slice(data);
        }
    }

    /// `emit_transfer_log`: nothing for a zero amount.
    pub fn push_transfer(&mut self, from: &Address, to: &Address, amount: &U256) {
        if amount.is_zero() {
            return;
        }
        let padded = |address: &Address| {
            let mut word = [0u8; 32];
            if let Some(tail) = word.get_mut(12..) {
                tail.copy_from_slice(&address.0);
            }
            B256(word)
        };
        self.push(
            SYSTEM_ADDRESS,
            &[TRANSFER_TOPIC, padded(from), padded(to)],
            &amount.to_be_bytes(),
        );
    }

    pub fn iter(&self) -> impl Iterator<Item = Log<'_>> {
        self.entries.iter().map(|entry| Log {
            address: entry.address,
            topics: entry
                .topics
                .get(..usize::from(entry.topic_count))
                .unwrap_or_default(),
            data: self
                .data
                .get(entry.data_start..entry.data_start.saturating_add(entry.data_len))
                .unwrap_or_default(),
        })
    }

    /// `len(rlp.encode(logs))`.
    pub fn encoded_len(&self) -> usize {
        rlp::list_len(self.payload_len())
    }

    /// Appends `rlp.encode(logs)`, each log `[address, [topic, ...], data]`, to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        rlp::write_list_header(out, self.payload_len());
        for log in self.iter() {
            rlp::write_list_header(out, log_payload(&log));
            rlp::write_bytes(out, &log.address.0);
            rlp::write_list_header(out, 33 * log.topics.len());
            for topic in log.topics {
                rlp::write_bytes(out, &topic.0);
            }
            rlp::write_bytes(out, log.data);
        }
    }

    fn payload_len(&self) -> usize {
        self.iter()
            .map(|log| rlp::list_len(log_payload(&log)))
            .sum()
    }

    /// `keccak256(rlp.encode(logs))`, encoded into `buffer` (cleared first and sized once for
    /// the whole list).
    pub fn hash<C: Crypto>(&self, buffer: &mut Vec<u8>, crypto: &C) -> B256 {
        buffer.clear();
        buffer.reserve_exact(self.encoded_len());
        self.encode(buffer);
        crypto.keccak256(buffer)
    }
}

/// The payload of `[address, [topic, ...], data]`.
fn log_payload(log: &Log<'_>) -> usize {
    let topics = 33 * log.topics.len();
    21 + rlp::list_len(topics) + rlp::bytes_len(log.data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;
    use primitives::hex;

    #[test]
    fn the_topic_is_the_transfer_signature() {
        assert_eq!(
            HostCrypto.keccak256(b"Transfer(address,address,uint256)"),
            TRANSFER_TOPIC
        );
    }

    #[test]
    fn no_logs_hash_to_the_empty_list() {
        // keccak256(rlp([])), the `logs` hash of a state test entry that logs nothing.
        let empty = hex::decode("1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347")
            .unwrap();
        assert_eq!(
            Logs::new().hash(&mut Vec::new(), &HostCrypto).0[..],
            empty[..]
        );
    }

    #[test]
    fn a_transfer_log_encodes_as_the_spec_log() {
        let mut logs = Logs::new();
        let (from, to) = (Address([0x11; 20]), Address([0x22; 20]));
        logs.push_transfer(&from, &to, &U256::ZERO);
        assert!(logs.is_empty());
        logs.push_transfer(&from, &to, &U256::from_u64(0x0102));
        let log = logs.iter().next().unwrap();
        assert_eq!(log.address, SYSTEM_ADDRESS);
        assert_eq!(log.topics.len(), 3);
        assert_eq!(log.topics[1].0[..12], [0; 12]);
        assert_eq!(log.topics[2].0[12..], [0x22; 20]);
        assert_eq!(log.data.len(), 32);
        assert_eq!(log.data[30..], [0x01, 0x02]);

        // rlp([[address, [t0, t1, t2], data]]) written out by hand: the 99-byte topic list and
        // the 155-byte log take two-byte headers.
        let mut expected = Vec::new();
        let log_payload = 21 + (2 + 3 * 33) + 33;
        rlp::write_list_header(&mut expected, 2 + log_payload);
        rlp::write_list_header(&mut expected, log_payload);
        rlp::write_bytes(&mut expected, &SYSTEM_ADDRESS.0);
        rlp::write_list_header(&mut expected, 99);
        for topic in log.topics {
            rlp::write_bytes(&mut expected, &topic.0);
        }
        rlp::write_bytes(&mut expected, log.data);
        let mut buffer = Vec::new();
        assert_eq!(
            logs.hash(&mut buffer, &HostCrypto),
            HostCrypto.keccak256(&expected)
        );
        assert_eq!(buffer, expected);
        assert_eq!(buffer.capacity(), expected.len());
    }

    #[test]
    fn truncating_drops_the_later_logs_and_their_data() {
        let mut logs = Logs::new();
        logs.push(Address([1; 20]), &[B256([7; 32])], &[1, 2, 3]);
        let mark = logs.len();
        logs.push(Address([2; 20]), &[], &[4, 5]);
        logs.push(Address([3; 20]), &[B256::ZERO; 5], &[]);
        assert_eq!(logs.iter().nth(2).unwrap().topics.len(), 4);
        logs.truncate(mark);
        assert_eq!(logs.len(), 1);
        let kept = logs.iter().next().unwrap();
        assert_eq!(
            (kept.address, kept.data),
            (Address([1; 20]), &[1u8, 2, 3][..])
        );
        logs.push(Address([4; 20]), &[], &[9]);
        assert_eq!(logs.iter().nth(1).unwrap().data, &[9]);
        logs.clear();
        assert!(logs.is_empty());
    }
}
