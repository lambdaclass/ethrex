use bytes::Bytes;
use ethereum_types::{Bloom, H160, H256, U256};
use rkyv::{
    Archive, Archived, Deserialize, Place, Serialize,
    rancor::{Fallible, Source},
    ser::{Allocator, Writer},
    vec::{ArchivedVec, VecResolver},
    with::{ArchiveWith, DeserializeWith, SerializeWith},
};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
};

use crate::types::{BlobSchedule, ForkBlobSchedule};

// Re-export H256Wrapper from ethrex-trie to avoid duplication
pub use ethrex_trie::rkyv_utils::H256Wrapper;

#[derive(Archive, Serialize, Deserialize)]
#[rkyv(remote = Vec<Vec<u8>>)]
pub struct VecVecWrapper {
    #[rkyv(getter = vec_vec_to_vec)]
    vec_vec: Vec<Vec<u8>>,
}

fn vec_vec_to_vec(vec_vec: &[Vec<u8>]) -> Vec<Vec<u8>> {
    vec_vec.iter().map(|b| b.to_vec()).collect()
}

impl From<VecVecWrapper> for Vec<Vec<u8>> {
    fn from(value: VecVecWrapper) -> Self {
        value.vec_vec
    }
}

#[derive(Archive, Serialize, Deserialize)]
#[rkyv(remote = U256)]
pub struct U256Wrapper([u64; 4]);

impl From<U256Wrapper> for U256 {
    fn from(value: U256Wrapper) -> Self {
        Self(value.0)
    }
}

/// Archives an `Option<U256>` with the layout of an `Option<u128>`, for a field that was one
/// when prover inputs a rollup store may still hold were written. `None` and a value up to
/// `u128::MAX` have the same bytes under both types, so archives from before and after the
/// change read the same way. A larger value, which an `Option<u128>` could not hold, is
/// archived out of line under a tag of its own.
pub struct OptionU256Wrapper;

#[derive(Archive, Serialize)]
pub enum OptionU256Layout {
    None,
    UpToU128Max(u128),
    AboveU128Max(Box<[u64; 4]>),
}

const _: () = assert!(
    size_of::<ArchivedOptionU256Layout>() == size_of::<Archived<Option<u128>>>()
        && align_of::<ArchivedOptionU256Layout>() == align_of::<Archived<Option<u128>>>()
);

impl From<&Option<U256>> for OptionU256Layout {
    fn from(value: &Option<U256>) -> Self {
        match value {
            None => Self::None,
            Some(value) if *value <= U256::from(u128::MAX) => Self::UpToU128Max(value.low_u128()),
            Some(value) => Self::AboveU128Max(Box::new(value.0)),
        }
    }
}

impl ArchiveWith<Option<U256>> for OptionU256Wrapper {
    type Archived = ArchivedOptionU256Layout;
    type Resolver = OptionU256LayoutResolver;

    fn resolve_with(value: &Option<U256>, resolver: Self::Resolver, out: Place<Self::Archived>) {
        OptionU256Layout::from(value).resolve(resolver, out);
    }
}

impl<S> SerializeWith<Option<U256>, S> for OptionU256Wrapper
where
    S: Fallible + Writer + ?Sized,
{
    fn serialize_with(
        value: &Option<U256>,
        serializer: &mut S,
    ) -> Result<Self::Resolver, S::Error> {
        OptionU256Layout::from(value).serialize(serializer)
    }
}

impl<D> DeserializeWith<ArchivedOptionU256Layout, Option<U256>, D> for OptionU256Wrapper
where
    D: Fallible + ?Sized,
{
    fn deserialize_with(
        value: &ArchivedOptionU256Layout,
        _: &mut D,
    ) -> Result<Option<U256>, D::Error> {
        Ok(match value {
            ArchivedOptionU256Layout::None => None,
            ArchivedOptionU256Layout::UpToU128Max(value) => Some(U256::from(value.to_native())),
            ArchivedOptionU256Layout::AboveU128Max(words) => {
                Some(U256(words.get().map(|word| word.to_native())))
            }
        })
    }
}

/// What a [`BlobSchedule`] is archived as: the layout it had before its `hegota` entry, which
/// prover inputs a rollup store may still hold were written with. Without that entry the bytes
/// are the same as then, so archives from before and after it read the same way.
#[derive(Archive, Serialize, Deserialize)]
pub struct BlobScheduleLayout {
    cancun: ForkBlobSchedule,
    prague: ForkBlobSchedule,
    osaka: ForkBlobSchedule,
    bpo1: ForkBlobSchedule,
    bpo2: ForkBlobSchedule,
    bpo3: Option<ForkBlobSchedule>,
    bpo4: Option<ForkBlobSchedule>,
    bpo5: Option<ForkBlobSchedule>,
    amsterdam: AmsterdamLayout,
}

/// The `amsterdam` entry, archived as the `Option` it is. A `hegota` entry is archived out of
/// line with it, under a tag of its own.
#[derive(Archive, Serialize, Deserialize)]
pub enum AmsterdamLayout {
    None,
    Some(ForkBlobSchedule),
    WithHegota(Box<(Option<ForkBlobSchedule>, ForkBlobSchedule)>),
}

const _: () = assert!(
    size_of::<ArchivedAmsterdamLayout>() == size_of::<Archived<Option<ForkBlobSchedule>>>()
        && align_of::<ArchivedAmsterdamLayout>()
            == align_of::<Archived<Option<ForkBlobSchedule>>>()
);

impl From<&BlobSchedule> for BlobScheduleLayout {
    fn from(schedule: &BlobSchedule) -> Self {
        let BlobSchedule {
            cancun,
            prague,
            osaka,
            bpo1,
            bpo2,
            bpo3,
            bpo4,
            bpo5,
            amsterdam,
            hegota,
        } = *schedule;
        let amsterdam = match (amsterdam, hegota) {
            (None, None) => AmsterdamLayout::None,
            (Some(amsterdam), None) => AmsterdamLayout::Some(amsterdam),
            (amsterdam, Some(hegota)) => AmsterdamLayout::WithHegota(Box::new((amsterdam, hegota))),
        };
        Self {
            cancun,
            prague,
            osaka,
            bpo1,
            bpo2,
            bpo3,
            bpo4,
            bpo5,
            amsterdam,
        }
    }
}

impl From<BlobScheduleLayout> for BlobSchedule {
    fn from(layout: BlobScheduleLayout) -> Self {
        let (amsterdam, hegota) = match layout.amsterdam {
            AmsterdamLayout::None => (None, None),
            AmsterdamLayout::Some(amsterdam) => (Some(amsterdam), None),
            AmsterdamLayout::WithHegota(entries) => (entries.0, Some(entries.1)),
        };
        Self {
            cancun: layout.cancun,
            prague: layout.prague,
            osaka: layout.osaka,
            bpo1: layout.bpo1,
            bpo2: layout.bpo2,
            bpo3: layout.bpo3,
            bpo4: layout.bpo4,
            bpo5: layout.bpo5,
            amsterdam,
            hegota,
        }
    }
}

impl Archive for BlobSchedule {
    type Archived = ArchivedBlobScheduleLayout;
    type Resolver = BlobScheduleLayoutResolver;

    fn resolve(&self, resolver: Self::Resolver, out: Place<Self::Archived>) {
        BlobScheduleLayout::from(self).resolve(resolver, out);
    }
}

impl<S> Serialize<S> for BlobSchedule
where
    S: Fallible + ?Sized,
    BlobScheduleLayout: Serialize<S>,
{
    fn serialize(&self, serializer: &mut S) -> Result<Self::Resolver, S::Error> {
        BlobScheduleLayout::from(self).serialize(serializer)
    }
}

impl<D> Deserialize<BlobSchedule, D> for ArchivedBlobScheduleLayout
where
    D: Fallible + ?Sized,
    ArchivedBlobScheduleLayout: Deserialize<BlobScheduleLayout, D>,
{
    fn deserialize(&self, deserializer: &mut D) -> Result<BlobSchedule, D::Error> {
        let layout: BlobScheduleLayout = self.deserialize(deserializer)?;
        Ok(layout.into())
    }
}

#[derive(Archive, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[rkyv(remote = H160)]
#[rkyv(derive(Ord, PartialOrd))]
pub struct H160Wrapper([u8; 20]);

impl From<H160Wrapper> for H160 {
    fn from(value: H160Wrapper) -> Self {
        Self(value.0)
    }
}

impl PartialEq for ArchivedH160Wrapper {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for ArchivedH160Wrapper {}

impl Hash for ArchivedH160Wrapper {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

#[derive(Archive, Serialize, Deserialize)]
#[rkyv(remote = Option<H160>)]
pub enum OptionH160Wrapper {
    Some(#[rkyv(with = H160Wrapper)] H160),
    None,
}

impl From<OptionH160Wrapper> for Option<H160> {
    fn from(value: OptionH160Wrapper) -> Self {
        if let OptionH160Wrapper::Some(x) = value {
            Some(x)
        } else {
            None
        }
    }
}

#[derive(Archive, Serialize, Deserialize)]
#[rkyv(remote = Bytes)]
pub struct BytesWrapper {
    #[rkyv(getter = bytes_to_vec)]
    bytes: Vec<u8>,
}

fn bytes_to_vec(bytes: &Bytes) -> Vec<u8> {
    bytes.to_vec()
}

impl From<BytesWrapper> for Bytes {
    fn from(value: BytesWrapper) -> Self {
        Self::copy_from_slice(&value.bytes)
    }
}

#[derive(Archive, Serialize, Deserialize)]
#[rkyv(remote = Bloom)]
pub struct BloomWrapper {
    #[rkyv(getter = bloom_to_bytes)]
    bloom_bytes: [u8; 256],
}

fn bloom_to_bytes(bloom: &Bloom) -> [u8; 256] {
    bloom.0
}

impl From<BloomWrapper> for Bloom {
    fn from(value: BloomWrapper) -> Self {
        Self::from_slice(&value.bloom_bytes)
    }
}

#[derive(Archive, Serialize, Deserialize)]
#[rkyv(remote = Option<H256>)]
pub enum OptionH256Wrapper {
    Some(#[rkyv(with = H256Wrapper)] H256),
    None,
}

impl From<OptionH256Wrapper> for Option<H256> {
    fn from(value: OptionH256Wrapper) -> Self {
        if let OptionH256Wrapper::Some(x) = value {
            Some(x)
        } else {
            None
        }
    }
}

#[derive(Archive, Serialize, Deserialize)]
#[rkyv(remote = Option<HashMap<H160, Vec<Vec<u8>>>>)]
pub enum OptionStorageWrapper {
    Some(
        #[rkyv(with = rkyv::with::MapKV<H160Wrapper, rkyv::with::AsBox>)]
        HashMap<H160, Vec<Vec<u8>>>,
    ),
    None,
}

impl From<OptionStorageWrapper> for Option<HashMap<H160, Vec<Vec<u8>>>> {
    fn from(value: OptionStorageWrapper) -> Self {
        if let OptionStorageWrapper::Some(x) = value {
            Some(x)
        } else {
            None
        }
    }
}
pub struct AccessListItemWrapper;

pub struct AccessListItemWrapperResolver {
    len: usize,
    inner: VecResolver,
}

impl ArchiveWith<(H160, Vec<H256>)> for AccessListItemWrapper {
    type Archived = ArchivedVec<u8>;
    type Resolver = AccessListItemWrapperResolver;
    fn resolve_with(
        _: &(H160, Vec<H256>),
        resolver: Self::Resolver,
        out: rkyv::Place<Self::Archived>,
    ) {
        ArchivedVec::resolve_from_len(resolver.len, resolver.inner, out);
    }
}

impl<S> SerializeWith<(H160, Vec<H256>), S> for AccessListItemWrapper
where
    S: Fallible + Allocator + Writer + ?Sized,
{
    fn serialize_with(
        field: &(H160, Vec<H256>),
        serializer: &mut S,
    ) -> Result<Self::Resolver, S::Error> {
        let mut encoded: Vec<u8> = Vec::new();
        // Encode Address
        encoded.extend_from_slice(&field.0.0);
        // Encode length of access list keys
        encoded.extend_from_slice(&(field.1.len() as u64).to_le_bytes());
        for slot in field.1.iter() {
            // Encode access list key
            encoded.extend_from_slice(&slot.0);
        }

        Ok(AccessListItemWrapperResolver {
            len: encoded.len(),
            inner: ArchivedVec::serialize_from_slice(encoded.as_slice(), serializer)?,
        })
    }
}

impl<D> DeserializeWith<Archived<Vec<u8>>, (H160, Vec<H256>), D> for AccessListItemWrapper
where
    D: Fallible<Error = rkyv::rancor::Error> + ?Sized,
{
    fn deserialize_with(
        field: &Archived<Vec<u8>>,
        _: &mut D,
    ) -> Result<(H160, Vec<H256>), D::Error> {
        let address = H160::from_slice(&field[0..20]);

        let access_list_length =
            u64::from_le_bytes(field[20..28].try_into().map_err(rkyv::rancor::Error::new)?)
                as usize;

        let mut access_list_keys = Vec::with_capacity(access_list_length);
        let mut start = 28_usize;
        let mut end = start + 32_usize; // 60
        for _ in 0..access_list_length {
            access_list_keys.push(H256::from_slice(&field[start..end]));
            start = end;
            end = start + 32_usize;
        }
        Ok((address, access_list_keys))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rkyv::rancor::Error;

    /// The two types a field can have around the change, between two other fields so that a
    /// difference in size or alignment moves the one after it.
    #[derive(Archive, Serialize)]
    struct WithU128 {
        before: u64,
        value: Option<u128>,
        after: bool,
    }

    #[derive(Archive, Serialize, Deserialize, Debug, PartialEq)]
    struct WithU256 {
        before: u64,
        #[rkyv(with = OptionU256Wrapper)]
        value: Option<U256>,
        after: bool,
    }

    #[test]
    fn option_u256_archives_as_an_option_u128_up_to_u128_max() {
        for value in [
            None,
            Some(0),
            Some(1),
            Some(u128::from(u64::MAX) + 1),
            Some(58_750_000_000_000_000_000_000),
            Some(u128::MAX),
        ] {
            let old = rkyv::to_bytes::<Error>(&WithU128 {
                before: 7,
                value,
                after: true,
            })
            .unwrap();
            let current = WithU256 {
                before: 7,
                value: value.map(U256::from),
                after: true,
            };
            assert_eq!(
                rkyv::to_bytes::<Error>(&current).unwrap().as_slice(),
                old.as_slice(),
                "{value:?}"
            );
            assert_eq!(rkyv::from_bytes::<WithU256, Error>(&old).unwrap(), current);
        }
    }

    /// [`BlobSchedule`] as it was declared, and so archived, before its `hegota` entry.
    #[derive(Archive, Serialize, Deserialize, Debug, PartialEq)]
    struct BlobScheduleWithoutHegota {
        cancun: ForkBlobSchedule,
        prague: ForkBlobSchedule,
        osaka: ForkBlobSchedule,
        bpo1: ForkBlobSchedule,
        bpo2: ForkBlobSchedule,
        bpo3: Option<ForkBlobSchedule>,
        bpo4: Option<ForkBlobSchedule>,
        bpo5: Option<ForkBlobSchedule>,
        amsterdam: Option<ForkBlobSchedule>,
    }

    /// `n` entries with values of their own, the rest absent.
    fn blob_entries(n: u32) -> impl Iterator<Item = Option<ForkBlobSchedule>> {
        (1..=n)
            .map(|i| {
                Some(ForkBlobSchedule {
                    base_fee_update_fraction: u64::from(i) << 40,
                    max: i << 16,
                    target: i,
                })
            })
            .chain(std::iter::repeat(None))
    }

    #[test]
    fn a_blob_schedule_without_a_hegota_entry_keeps_its_archive() {
        for n in 5..=9 {
            let mut entries = blob_entries(n);
            let mut entry = || entries.next().flatten();
            let old = BlobScheduleWithoutHegota {
                cancun: entry().unwrap(),
                prague: entry().unwrap(),
                osaka: entry().unwrap(),
                bpo1: entry().unwrap(),
                bpo2: entry().unwrap(),
                bpo3: entry(),
                bpo4: entry(),
                bpo5: entry(),
                amsterdam: entry(),
            };
            let current = BlobSchedule {
                cancun: old.cancun,
                prague: old.prague,
                osaka: old.osaka,
                bpo1: old.bpo1,
                bpo2: old.bpo2,
                bpo3: old.bpo3,
                bpo4: old.bpo4,
                bpo5: old.bpo5,
                amsterdam: old.amsterdam,
                hegota: None,
            };
            let archive = rkyv::to_bytes::<Error>(&old).unwrap();
            assert_eq!(
                rkyv::to_bytes::<Error>(&current).unwrap().as_slice(),
                archive.as_slice(),
                "{n} entries"
            );
            assert_eq!(
                rkyv::from_bytes::<BlobSchedule, Error>(&archive).unwrap(),
                current
            );
        }
    }

    /// The entry survives, with and without an `amsterdam` one, and a version that does not
    /// know it rejects the archive instead of reading a schedule without it.
    #[test]
    fn a_hegota_blob_entry_survives_its_archive() {
        let mut entries = blob_entries(2);
        let (amsterdam, hegota) = (entries.next().flatten(), entries.next().flatten());
        for amsterdam in [None, amsterdam] {
            let schedule = BlobSchedule {
                amsterdam,
                hegota,
                ..Default::default()
            };
            let archive = rkyv::to_bytes::<Error>(&schedule).unwrap();
            assert_eq!(
                rkyv::from_bytes::<BlobSchedule, Error>(&archive).unwrap(),
                schedule
            );
            assert!(rkyv::from_bytes::<BlobScheduleWithoutHegota, Error>(&archive).is_err());
        }
    }

    #[test]
    fn option_u256_above_u128_max_survives_its_archive() {
        for value in [
            U256::from(u128::MAX) + 1,
            U256::MAX - U256::from(1023),
            U256::MAX,
        ] {
            let config = WithU256 {
                before: 7,
                value: Some(value),
                after: true,
            };
            let bytes = rkyv::to_bytes::<Error>(&config).unwrap();
            assert_eq!(rkyv::from_bytes::<WithU256, Error>(&bytes).unwrap(), config);
        }
    }
}
