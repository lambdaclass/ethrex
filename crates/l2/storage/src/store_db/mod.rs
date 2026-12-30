use std::hash::{BuildHasher, Hasher, RandomState};

use crate::error::RollupStoreError;

pub mod in_memory;
#[cfg(feature = "sql")]
pub mod sql;

/// The largest integer that the database can hold.
const MAX_SEAL_GENERATION: u64 = u64::MAX / 2;

/// Returns the generation of a batch about to be sealed. `last` is the one of the last batch that was
/// sealed with its number, if any. It is an error if there isn't a higher one.
///
/// The first one is random. A prover can work on a batch for longer than the store lasts, if it is in
/// memory or its files are removed, and the batches of the next store have the same numbers. It is
/// never 0, which is for the batches that were sealed by a version without generations.
fn next_seal_generation(batch_number: u64, last: Option<u64>) -> Result<u64, RollupStoreError> {
    let Some(last) = last else {
        // The keys of each `RandomState` are random. Half of the generations are left to go on from it.
        let random = RandomState::new().build_hasher().finish();
        return Ok(random % (MAX_SEAL_GENERATION / 2) + 1);
    };
    last.checked_add(1)
        .filter(|next| *next <= MAX_SEAL_GENERATION)
        .ok_or(RollupStoreError::NoSealGenerationLeft(batch_number))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_first_generation_is_another_one_each_time() {
        let first: Vec<_> = (0..100)
            .map(|_| next_seal_generation(1, None).unwrap())
            .collect();
        for (index, generation) in first.iter().enumerate() {
            assert!((1..=MAX_SEAL_GENERATION / 2).contains(generation));
            assert!(!first.iter().skip(index + 1).any(|g| g == generation));
        }
    }

    #[test]
    fn a_generation_is_never_used_again() {
        assert_eq!(next_seal_generation(1, Some(0)).unwrap(), 1);
        let last = MAX_SEAL_GENERATION;
        assert_eq!(i64::try_from(last), Ok(i64::MAX));
        assert_eq!(next_seal_generation(1, Some(last - 1)).unwrap(), last);
        for last in [last, last + 1, u64::MAX] {
            assert!(matches!(
                next_seal_generation(7, Some(last)),
                Err(RollupStoreError::NoSealGenerationLeft(7))
            ));
        }
    }
}
