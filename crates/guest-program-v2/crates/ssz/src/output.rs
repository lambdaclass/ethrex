//! The guest's public output: the SSZ `StatelessValidationResult` (`stateless.py`).

use primitives::B256;

pub const OUTPUT_SIZE: usize = 43;

/// What the spec returns when it cannot produce a result
/// (`stateless_guest.py:_default_failed_stateless_output`): a zero schema id marks it.
pub const SENTINEL: [u8; OUTPUT_SIZE] = [0; OUTPUT_SIZE];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidationResult {
    pub new_payload_request_root: B256,
    pub successful_validation: bool,
    pub chain_id: u64,
    pub schema_id: u16,
}

impl ValidationResult {
    /// Root, validity byte, then chain id and schema id little-endian: SSZ `uint`s, although
    /// the input carries its schema id big-endian.
    pub fn encode(&self) -> [u8; OUTPUT_SIZE] {
        crypto::profile_scope!(SchemaOutput);
        let mut out = [0u8; OUTPUT_SIZE];
        let bytes = self
            .new_payload_request_root
            .0
            .into_iter()
            .chain([u8::from(self.successful_validation)])
            .chain(self.chain_id.to_le_bytes())
            .chain(self.schema_id.to_le_bytes());
        for (slot, byte) in out.iter_mut().zip(bytes) {
            *slot = byte;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_layout_is_root_flag_chain_id_schema_id() {
        let result = ValidationResult {
            new_payload_request_root: B256([0xab; 32]),
            successful_validation: true,
            chain_id: 0x0102_0304_0506_0708,
            schema_id: 0x1501,
        };
        let out = result.encode();
        assert_eq!(out[..32], [0xab; 32]);
        assert_eq!(out[32], 1);
        assert_eq!(out[33..41], [8, 7, 6, 5, 4, 3, 2, 1]);
        // The schema id is an SSZ uint16, so 0x1501 goes out little-endian as 01 15.
        assert_eq!(out[41..], [0x01, 0x15]);
    }

    #[test]
    fn invalid_result_has_a_zero_flag_and_is_not_the_sentinel() {
        let result = ValidationResult {
            new_payload_request_root: B256::ZERO,
            successful_validation: false,
            chain_id: 0,
            schema_id: 0x1501,
        };
        let out = result.encode();
        assert_eq!(out[32], 0);
        assert_ne!(out, SENTINEL);
    }
}
