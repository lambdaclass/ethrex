//! `StatelessInput` as views into the input bytes (`stateless.py`, `execution_engine/types.py`,
//! `execution_engine/requests.py`).
//!
//! Every view is checked when it is built, so reading one never fails afterwards. Scopes nest:
//! a variable-size field runs from its offset to the next field's offset, and the last one to
//! the end of its container. That is why bytes after the body extend the last witness header
//! instead of being rejected.
//!
//! remerkleable also bounds every progressive list at 2^32 bytes (`max_byte_length`). No check
//! here needs it: every progressive list in `StatelessInput` ends at a 32-bit offset of a later
//! field, so it is shorter than 2^32 bytes by construction.

use primitives::{Address, B256, U256};

pub const MAX_WITNESS_HEADERS: usize = 256;
pub const MAX_BYTES_PER_WITNESS_NODE: usize = 1 << 10;
pub const MAX_BYTES_PER_CODE: usize = 1 << 16;
pub const MAX_BYTES_PER_HEADER: usize = 1 << 10;
pub const MAX_EXTRA_DATA_BYTES: usize = 32;
/// Amsterdam's limit on a request's versioned hashes, a `List[Bytes32, 4096]` in the spec;
/// eth-act's 0x1401 request has a progressive list, which has none.
pub const MAX_BLOB_COMMITMENTS_PER_BLOCK: usize = 4096;

/// Field sizes of the fixed-size containers in declaration order. Every field is a uint64 or a
/// byte vector, so a field's root is its bytes merkleized as a byte vector.
pub const WITHDRAWAL_FIELDS: [usize; 4] = [8, 8, 20, 8];
pub const DEPOSIT_REQUEST_FIELDS: [usize; 5] = [48, 32, 8, 96, 8];
pub const WITHDRAWAL_REQUEST_FIELDS: [usize; 3] = [20, 48, 8];
pub const CONSOLIDATION_REQUEST_FIELDS: [usize; 3] = [20, 48, 48];
pub const BUILDER_DEPOSIT_REQUEST_FIELDS: [usize; 4] = [48, 32, 8, 96];
pub const BUILDER_EXIT_REQUEST_FIELDS: [usize; 2] = [20, 48];

pub const WITHDRAWAL_SIZE: usize = total(&WITHDRAWAL_FIELDS);
pub const DEPOSIT_REQUEST_SIZE: usize = total(&DEPOSIT_REQUEST_FIELDS);
pub const WITHDRAWAL_REQUEST_SIZE: usize = total(&WITHDRAWAL_REQUEST_FIELDS);
pub const CONSOLIDATION_REQUEST_SIZE: usize = total(&CONSOLIDATION_REQUEST_FIELDS);
pub const BUILDER_DEPOSIT_REQUEST_SIZE: usize = total(&BUILDER_DEPOSIT_REQUEST_FIELDS);
pub const BUILDER_EXIT_REQUEST_SIZE: usize = total(&BUILDER_EXIT_REQUEST_FIELDS);

const fn total(fields: &[usize]) -> usize {
    let mut sum = 0;
    let mut index = 0;
    while index < fields.len() {
        sum += fields[index];
        index += 1;
    }
    sum
}

const OFFSET_SIZE: usize = 4;

/// Fixed-part sizes: `ExecutionPayloadV4` and `ExecutionRequestsGloas` for Amsterdam,
/// `ExecutionPayloadV3` and `ExecutionRequestsElectraFulu` for BPO2 (eth-act's schema crate).
const STATELESS_INPUT_FIXED: usize = 16;
const NEW_PAYLOAD_REQUEST_FIXED: usize = 44;
const EXECUTION_PAYLOAD_V4_FIXED: usize = 540;
const EXECUTION_PAYLOAD_V3_FIXED: usize = 528;
const EXECUTION_REQUESTS_GLOAS_FIXED: usize = 20;
const EXECUTION_REQUESTS_ELECTRA_FULU_FIXED: usize = 12;
const EXECUTION_WITNESS_FIXED: usize = 12;

/// The shape of the `NewPayloadRequest` a body carries, which its schema id selects
/// (0x1501 the spec's, 0x1401 eth-act's). The rest of `StatelessInput` is the same for both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadFork {
    /// `NewPayloadRequestElectraFulu` (schema 0x1401, BPO2): `ExecutionPayloadV3`,
    /// 17 fields without `block_access_list` and `slot_number`, and the deposit, withdrawal
    /// and consolidation request lists.
    ElectraFulu,
    /// `NewPayloadRequestGloas` (schema 0x1501, Amsterdam): `ExecutionPayloadV4`, 19 fields, and
    /// the five request lists of `execution_engine/requests.py`.
    Gloas,
}

/// Why a body is not the canonical encoding of a `StatelessInput`. Every one gives the
/// sentinel; the variants only say which rule caught it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// A scope shorter than its container's fixed part, or shorter than the offset it
    /// starts with.
    Truncated,
    /// A container's first offset is not its fixed-part size.
    FirstOffset,
    /// An offset below the one before it, or past the end of its scope.
    OffsetOutOfOrder,
    /// A non-empty list of variable-size elements whose first offset is zero or not a
    /// multiple of 4.
    ListFirstOffset,
    /// A byte list over its limit.
    ByteListTooLong,
    /// More elements than the list's limit.
    TooManyElements,
    /// A list of fixed-size elements that is not a whole number of them.
    PartialElement,
}

#[derive(Debug, Clone, Copy)]
pub struct StatelessInput<'a> {
    pub new_payload_request: NewPayloadRequest<'a>,
    pub witness: ExecutionWitness<'a>,
    pub chain_id: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct NewPayloadRequest<'a> {
    /// Which shape the request was decoded as; its root and the header it implies follow it.
    pub fork: PayloadFork,
    pub execution_payload: ExecutionPayload<'a>,
    pub versioned_hashes: FixedList<'a, 32>,
    pub parent_beacon_block_root: B256,
    pub execution_requests: ExecutionRequests<'a>,
}

#[derive(Debug, Clone, Copy)]
pub struct ExecutionPayload<'a> {
    pub parent_hash: B256,
    pub fee_recipient: Address,
    pub state_root: B256,
    pub receipts_root: B256,
    pub logs_bloom: &'a [u8; 256],
    pub prev_randao: B256,
    pub block_number: u64,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub timestamp: u64,
    pub extra_data: &'a [u8],
    pub base_fee_per_gas: U256,
    pub block_hash: B256,
    /// Raw EIP-2718 transactions.
    pub transactions: VarList<'a>,
    pub withdrawals: FixedList<'a, WITHDRAWAL_SIZE>,
    pub blob_gas_used: u64,
    pub excess_blob_gas: u64,
    /// The RLP of the block access list, never decoded by the spec. Empty under
    /// [`PayloadFork::ElectraFulu`], whose payload has no such field.
    pub block_access_list: &'a [u8],
    /// Zero under [`PayloadFork::ElectraFulu`], whose payload has no such field.
    pub slot_number: u64,
}

/// The request lists; under [`PayloadFork::ElectraFulu`] the two builder lists are empty, since
/// its container has no such fields.
#[derive(Debug, Clone, Copy)]
pub struct ExecutionRequests<'a> {
    pub deposits: FixedList<'a, DEPOSIT_REQUEST_SIZE>,
    pub withdrawals: FixedList<'a, WITHDRAWAL_REQUEST_SIZE>,
    pub consolidations: FixedList<'a, CONSOLIDATION_REQUEST_SIZE>,
    pub builder_deposits: FixedList<'a, BUILDER_DEPOSIT_REQUEST_SIZE>,
    pub builder_exits: FixedList<'a, BUILDER_EXIT_REQUEST_SIZE>,
}

#[derive(Debug, Clone, Copy)]
pub struct ExecutionWitness<'a> {
    /// Trie node preimages, each at most [`MAX_BYTES_PER_WITNESS_NODE`] bytes.
    pub state: VarList<'a>,
    /// Contract codes, each at most [`MAX_BYTES_PER_CODE`] bytes.
    pub codes: VarList<'a>,
    /// RLP block headers, oldest first, at most [`MAX_WITNESS_HEADERS`] of at most
    /// [`MAX_BYTES_PER_HEADER`] bytes.
    pub headers: VarList<'a>,
}

/// A list of fixed-size elements: the elements themselves, back to back.
#[derive(Debug, Clone, Copy)]
pub struct FixedList<'a, const N: usize> {
    items: &'a [[u8; N]],
}

impl<'a, const N: usize> FixedList<'a, N> {
    fn decode(scope: &'a [u8]) -> Result<Self, DecodeError> {
        let (items, rest) = scope.as_chunks::<N>();
        if rest.is_empty() {
            Ok(Self { items })
        } else {
            Err(DecodeError::PartialElement)
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&'a [u8; N]> {
        self.items.get(index)
    }

    pub fn iter(&self) -> core::slice::Iter<'a, [u8; N]> {
        self.items.iter()
    }

    /// The elements back to back, as they lie in the input: their SSZ encoding.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.items.as_flattened()
    }
}

/// A list of variable-size elements: a table of 4-byte offsets, then the elements. Element `i`
/// runs from offset `i` to offset `i + 1`, the last one to the end of the list.
#[derive(Debug, Clone, Copy)]
pub struct VarList<'a> {
    scope: &'a [u8],
    count: usize,
}

impl<'a> VarList<'a> {
    fn decode(scope: &'a [u8], max_count: usize, max_element: usize) -> Result<Self, DecodeError> {
        if scope.is_empty() {
            return Ok(Self { scope, count: 0 });
        }
        let first = offset_at(scope, 0)?;
        // The first offset is also the size of the offset table, so it gives the count. Zero
        // would describe an empty list followed by bytes nothing reads.
        if first == 0 || first % OFFSET_SIZE != 0 {
            return Err(DecodeError::ListFirstOffset);
        }
        if first > scope.len() {
            return Err(DecodeError::OffsetOutOfOrder);
        }
        let count = first / OFFSET_SIZE;
        if count > max_count {
            return Err(DecodeError::TooManyElements);
        }
        // Each element's end in turn: the offsets after the first, read from the table in one
        // pass, then the end of the scope.
        let table = scope.get(..first).ok_or(DecodeError::Truncated)?;
        let ends = table
            .as_chunks::<OFFSET_SIZE>()
            .0
            .iter()
            .skip(1)
            .map(|offset| u32::from_le_bytes(*offset) as usize)
            .chain([scope.len()]);
        let mut start = first;
        for end in ends {
            if end < start || end > scope.len() {
                return Err(DecodeError::OffsetOutOfOrder);
            }
            if end - start > max_element {
                return Err(DecodeError::ByteListTooLong);
            }
            start = end;
        }
        Ok(Self { scope, count })
    }

    /// Where element `index` starts; for `index == count`, the end of the list.
    fn boundary(&self, index: usize) -> Option<usize> {
        if index == self.count {
            return Some(self.scope.len());
        }
        offset_at(self.scope, index.checked_mul(OFFSET_SIZE)?).ok()
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn get(&self, index: usize) -> Option<&'a [u8]> {
        if index >= self.count {
            return None;
        }
        let start = self.boundary(index)?;
        let end = self.boundary(index.checked_add(1)?)?;
        self.scope.get(start..end)
    }

    pub fn iter(&self) -> VarListIter<'a> {
        let table = self
            .scope
            .get(..self.count * OFFSET_SIZE)
            .unwrap_or_default()
            .as_chunks::<OFFSET_SIZE>()
            .0;
        VarListIter {
            list: *self,
            next: 0,
            start: table
                .first()
                .map_or(0, |offset| u32::from_le_bytes(*offset) as usize),
            table,
        }
    }
}

#[derive(Clone)]
pub struct VarListIter<'a> {
    list: VarList<'a>,
    next: usize,
    /// Where element `next` starts: the end of the one before, so each step reads one offset.
    start: usize,
    /// The list's offset table.
    table: &'a [[u8; OFFSET_SIZE]],
}

impl<'a> Iterator for VarListIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.next >= self.list.count {
            return None;
        }
        let end = match self.table.get(self.next + 1) {
            Some(offset) => u32::from_le_bytes(*offset) as usize,
            None => self.list.scope.len(),
        };
        let item = self.list.scope.get(self.start..end)?;
        self.start = end;
        self.next += 1;
        Some(item)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.list.count.saturating_sub(self.next);
        (left, Some(left))
    }
}

impl ExactSizeIterator for VarListIter<'_> {}

/// Decodes the SSZ body of an Amsterdam (0x1501) `StatelessInput`: the input after its 2-byte
/// schema id.
pub fn decode_stateless_input(body: &[u8]) -> Result<StatelessInput<'_>, DecodeError> {
    decode_stateless_input_as(body, PayloadFork::Gloas)
}

/// Decodes the SSZ body of a `StatelessInput` whose request has `fork`'s shape. A body of the
/// other shape fails at the payload's fixed part (528 bytes against 540), so the two schema
/// ids accept disjoint sets of bodies.
pub fn decode_stateless_input_as(
    body: &[u8],
    fork: PayloadFork,
) -> Result<StatelessInput<'_>, DecodeError> {
    crypto::profile_scope!(SszDecode);
    let (fixed, [request, witness]) = container(body, STATELESS_INPUT_FIXED, [0, 4])?;
    Ok(StatelessInput {
        new_payload_request: new_payload_request(request, fork)?,
        witness: execution_witness(witness)?,
        chain_id: uint64(fixed, 8)?,
    })
}

fn new_payload_request(
    scope: &[u8],
    fork: PayloadFork,
) -> Result<NewPayloadRequest<'_>, DecodeError> {
    let (fixed, [payload, versioned_hashes, requests]) =
        container(scope, NEW_PAYLOAD_REQUEST_FIXED, [0, 4, 40])?;
    let execution_payload = execution_payload(payload, fork)?;
    let versioned_hashes = FixedList::decode(versioned_hashes)?;
    if fork == PayloadFork::Gloas && versioned_hashes.len() > MAX_BLOB_COMMITMENTS_PER_BLOCK {
        return Err(DecodeError::TooManyElements);
    }
    Ok(NewPayloadRequest {
        fork,
        execution_payload,
        versioned_hashes,
        parent_beacon_block_root: B256(*bytes_at(fixed, 8)?),
        execution_requests: execution_requests(requests, fork)?,
    })
}

fn execution_payload(scope: &[u8], fork: PayloadFork) -> Result<ExecutionPayload<'_>, DecodeError> {
    // V3 is V4 without its last two fields, so the fields they share sit at the same positions.
    let (fixed, [extra_data, transactions, withdrawals], block_access_list) = match fork {
        PayloadFork::Gloas => {
            let (fixed, [extra_data, transactions, withdrawals, block_access_list]) =
                container(scope, EXECUTION_PAYLOAD_V4_FIXED, [436, 504, 508, 528])?;
            (
                fixed,
                [extra_data, transactions, withdrawals],
                block_access_list,
            )
        }
        PayloadFork::ElectraFulu => {
            let (fixed, fields) = container(scope, EXECUTION_PAYLOAD_V3_FIXED, [436, 504, 508])?;
            (fixed, fields, &[][..])
        }
    };
    let slot_number = match fork {
        PayloadFork::Gloas => uint64(fixed, 532)?,
        PayloadFork::ElectraFulu => 0,
    };
    if extra_data.len() > MAX_EXTRA_DATA_BYTES {
        return Err(DecodeError::ByteListTooLong);
    }
    Ok(ExecutionPayload {
        parent_hash: B256(*bytes_at(fixed, 0)?),
        fee_recipient: Address(*bytes_at(fixed, 32)?),
        state_root: B256(*bytes_at(fixed, 52)?),
        receipts_root: B256(*bytes_at(fixed, 84)?),
        logs_bloom: bytes_at(fixed, 116)?,
        prev_randao: B256(*bytes_at(fixed, 372)?),
        block_number: uint64(fixed, 404)?,
        gas_limit: uint64(fixed, 412)?,
        gas_used: uint64(fixed, 420)?,
        timestamp: uint64(fixed, 428)?,
        extra_data,
        base_fee_per_gas: uint256(bytes_at(fixed, 440)?),
        block_hash: B256(*bytes_at(fixed, 472)?),
        transactions: VarList::decode(transactions, usize::MAX, usize::MAX)?,
        withdrawals: FixedList::decode(withdrawals)?,
        blob_gas_used: uint64(fixed, 512)?,
        excess_blob_gas: uint64(fixed, 520)?,
        block_access_list,
        slot_number,
    })
}

fn execution_requests(
    scope: &[u8],
    fork: PayloadFork,
) -> Result<ExecutionRequests<'_>, DecodeError> {
    let [
        deposits,
        withdrawals,
        consolidations,
        builder_deposits,
        builder_exits,
    ] = match fork {
        PayloadFork::Gloas => {
            container(scope, EXECUTION_REQUESTS_GLOAS_FIXED, [0, 4, 8, 12, 16])?.1
        }
        PayloadFork::ElectraFulu => {
            let (_, [deposits, withdrawals, consolidations]) =
                container(scope, EXECUTION_REQUESTS_ELECTRA_FULU_FIXED, [0, 4, 8])?;
            [deposits, withdrawals, consolidations, &[][..], &[][..]]
        }
    };
    Ok(ExecutionRequests {
        deposits: FixedList::decode(deposits)?,
        withdrawals: FixedList::decode(withdrawals)?,
        consolidations: FixedList::decode(consolidations)?,
        builder_deposits: FixedList::decode(builder_deposits)?,
        builder_exits: FixedList::decode(builder_exits)?,
    })
}

fn execution_witness(scope: &[u8]) -> Result<ExecutionWitness<'_>, DecodeError> {
    let (_, [state, codes, headers]) = container(scope, EXECUTION_WITNESS_FIXED, [0, 4, 8])?;
    Ok(ExecutionWitness {
        state: VarList::decode(state, usize::MAX, MAX_BYTES_PER_WITNESS_NODE)?,
        codes: VarList::decode(codes, usize::MAX, MAX_BYTES_PER_CODE)?,
        headers: VarList::decode(headers, MAX_WITNESS_HEADERS, MAX_BYTES_PER_HEADER)?,
    })
}

/// Splits a container into its fixed part and the scopes of its `N` variable-size fields,
/// whose offsets sit at `offset_positions` in the fixed part, in field order.
fn container<const N: usize>(
    scope: &[u8],
    fixed_size: usize,
    offset_positions: [usize; N],
) -> Result<(&[u8], [&[u8]; N]), DecodeError> {
    let fixed = scope.get(..fixed_size).ok_or(DecodeError::Truncated)?;
    let mut offsets = [0usize; N];
    for (offset, position) in offsets.iter_mut().zip(offset_positions) {
        *offset = offset_at(fixed, position)?;
    }
    // A first offset past the fixed part leaves a gap that re-encoding would not write.
    if offsets.first() != Some(&fixed_size) {
        return Err(DecodeError::FirstOffset);
    }
    let empty: &[u8] = &[];
    let mut fields = [empty; N];
    let ends = offsets.iter().skip(1).copied().chain([scope.len()]);
    for ((field, start), end) in fields.iter_mut().zip(offsets).zip(ends) {
        *field = scope.get(start..end).ok_or(DecodeError::OffsetOutOfOrder)?;
    }
    Ok((fixed, fields))
}

fn offset_at(bytes: &[u8], at: usize) -> Result<usize, DecodeError> {
    Ok(u32::from_le_bytes(*bytes_at(bytes, at)?) as usize)
}

fn bytes_at<const L: usize>(bytes: &[u8], at: usize) -> Result<&[u8; L], DecodeError> {
    bytes
        .get(at..)
        .and_then(<[u8]>::first_chunk)
        .ok_or(DecodeError::Truncated)
}

fn uint64(fixed: &[u8], at: usize) -> Result<u64, DecodeError> {
    Ok(u64::from_le_bytes(*bytes_at(fixed, at)?))
}

fn uint256(bytes: &[u8; 32]) -> U256 {
    let mut limbs = [0u64; 4];
    let (words, _) = bytes.as_chunks::<8>();
    for (limb, word) in limbs.iter_mut().zip(words) {
        *limb = u64::from_le_bytes(*word);
    }
    U256(limbs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_sizes_match_the_spec() {
        // execution_engine/requests.py: DEPOSIT_REQUEST_SIZE and its siblings.
        assert_eq!(WITHDRAWAL_SIZE, 44);
        assert_eq!(DEPOSIT_REQUEST_SIZE, 48 + 32 + 8 + 96 + 8);
        assert_eq!(WITHDRAWAL_REQUEST_SIZE, 20 + 48 + 8);
        assert_eq!(CONSOLIDATION_REQUEST_SIZE, 20 + 48 + 48);
        assert_eq!(BUILDER_DEPOSIT_REQUEST_SIZE, 184);
        assert_eq!(BUILDER_EXIT_REQUEST_SIZE, 68);
    }

    #[test]
    fn uint256_reads_little_endian() {
        let mut bytes = [0u8; 32];
        bytes[0] = 0x01;
        bytes[8] = 0x02;
        bytes[31] = 0x80;
        let value = uint256(&bytes);
        assert_eq!(value.0, [1, 2, 0, 0x8000_0000_0000_0000]);
    }

    #[test]
    fn container_splits_fields_at_their_offsets() {
        // Fixed part: offset, 2 fixed bytes, offset; then the two fields.
        let scope = [10, 0, 0, 0, 0xaa, 0xbb, 12, 0, 0, 0, 1, 2, 3];
        let (fixed, [first, second]) = container(&scope, 10, [0, 6]).unwrap();
        assert_eq!(fixed, &scope[..10]);
        assert_eq!(first, &[1, 2]);
        assert_eq!(second, &[3]);
    }

    #[test]
    fn container_rejects_offsets_past_scope_and_out_of_order() {
        let past = [10, 0, 0, 0, 0xaa, 0xbb, 14, 0, 0, 0, 1, 2, 3];
        assert_eq!(
            container(&past, 10, [0, 6]),
            Err(DecodeError::OffsetOutOfOrder)
        );
        let backwards = [10, 0, 0, 0, 0xaa, 0xbb, 9, 0, 0, 0, 1, 2, 3];
        assert_eq!(
            container(&backwards, 10, [0, 6]),
            Err(DecodeError::OffsetOutOfOrder)
        );
        let gap = [11, 0, 0, 0, 0xaa, 0xbb, 12, 0, 0, 0, 1, 2, 3];
        assert_eq!(container(&gap, 10, [0, 6]), Err(DecodeError::FirstOffset));
        assert_eq!(
            container(&gap[..9], 10, [0, 6]),
            Err(DecodeError::Truncated)
        );
    }

    #[test]
    fn var_list_reads_its_elements() {
        let scope = [8, 0, 0, 0, 10, 0, 0, 0, 0xaa, 0xbb, 0xcc];
        let list = VarList::decode(&scope, 2, 2).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list.get(0), Some(&[0xaa, 0xbb][..]));
        assert_eq!(list.get(1), Some(&[0xcc][..]));
        assert_eq!(list.get(2), None);
        let items: Vec<&[u8]> = list.iter().collect();
        assert_eq!(items, [&[0xaa, 0xbb][..], &[0xcc][..]]);
        // The iterator knows how many elements are left, which the witness tables presize by.
        let mut iter = list.iter();
        assert_eq!(iter.len(), 2);
        iter.next();
        assert_eq!(iter.size_hint(), (1, Some(1)));
        iter.next();
        assert_eq!((iter.len(), iter.next()), (0, None));
        assert_eq!(VarList::decode(&[], 2, 2).unwrap().iter().len(), 0);
        assert_eq!(
            VarList::decode(&scope, 1, 2).unwrap_err(),
            DecodeError::TooManyElements
        );
        assert_eq!(
            VarList::decode(&scope, 2, 1).unwrap_err(),
            DecodeError::ByteListTooLong
        );
    }

    #[test]
    fn var_list_iteration_reads_what_indexing_reads() {
        // Lists of 0 to 6 elements, some empty, each element's length from a small pattern.
        for count in 0..7usize {
            let lengths: Vec<usize> = (0..count).map(|i| (i * 5 + 3) % 4).collect();
            let mut scope = Vec::new();
            let mut offset = 4 * count;
            for length in &lengths {
                scope.extend_from_slice(&(offset as u32).to_le_bytes());
                offset += length;
            }
            for (i, length) in lengths.iter().enumerate() {
                scope.extend((0..*length).map(|j| (i * 16 + j) as u8));
            }
            let list = VarList::decode(&scope, 8, 8).unwrap();
            let indexed: Vec<&[u8]> = (0..list.len()).map(|i| list.get(i).unwrap()).collect();
            let iterated: Vec<&[u8]> = list.iter().collect();
            assert_eq!(iterated, indexed, "{count} elements");
            assert_eq!(list.iter().len(), count);
        }
    }

    #[test]
    fn var_list_offsets_must_frame_the_scope() {
        assert_eq!(
            VarList::decode(&[4, 0, 0], 9, 9).unwrap_err(),
            DecodeError::Truncated
        );
        assert_eq!(
            VarList::decode(&[0, 0, 0, 0, 1], 9, 9).unwrap_err(),
            DecodeError::ListFirstOffset
        );
        assert_eq!(
            VarList::decode(&[5, 0, 0, 0, 1], 9, 9).unwrap_err(),
            DecodeError::ListFirstOffset
        );
        assert_eq!(
            VarList::decode(&[8, 0, 0, 0, 1], 9, 9).unwrap_err(),
            DecodeError::OffsetOutOfOrder
        );
        let backwards = [8, 0, 0, 0, 7, 0, 0, 0, 1];
        assert_eq!(
            VarList::decode(&backwards, 9, 9).unwrap_err(),
            DecodeError::OffsetOutOfOrder
        );
        let past = [8, 0, 0, 0, 10, 0, 0, 0, 1];
        assert_eq!(
            VarList::decode(&past, 9, 9).unwrap_err(),
            DecodeError::OffsetOutOfOrder
        );
        let empty_elements = [8, 0, 0, 0, 8, 0, 0, 0];
        let list = VarList::decode(&empty_elements, 9, 0).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list.get(1), Some(&[][..]));
    }

    #[test]
    fn fixed_list_requires_whole_elements() {
        let list = FixedList::<3>::decode(&[1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list.get(1), Some(&[4, 5, 6]));
        assert!(FixedList::<3>::decode(&[]).unwrap().is_empty());
        assert_eq!(
            FixedList::<3>::decode(&[1, 2, 3, 4]).unwrap_err(),
            DecodeError::PartialElement
        );
    }

    #[test]
    fn fixed_list_bytes_are_its_elements_back_to_back() {
        let list = FixedList::<3>::decode(&[1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(list.as_bytes(), &[1, 2, 3, 4, 5, 6]);
        assert_eq!(
            FixedList::<3>::decode(&[]).unwrap().as_bytes(),
            &[] as &[u8]
        );
    }
}
