//! Writing a struct's fields as entries of an enclosing JSON object, for the result types
//! that inline the fields of a header, a transaction or a part of a receipt among their own.
//!
//! [`FlatFields`] is a serializer that takes a struct, or a map, and writes each of its
//! fields straight into the object being written, in the struct's order, with the names,
//! formats and skipped fields its own `Serialize` gives them. So the inlined fields come
//! out byte for byte as the struct writes them, and stay so when its fields change.

use std::fmt;

use ethrex_common::{serde_utils, types::BlockHeader};
use serde::{
    Serialize, Serializer,
    ser::{Error, Impossible, SerializeMap, SerializeStruct},
};

/// Writes the fields of the struct or map it is given into `M`, the object being written.
/// Anything else is an error.
pub(crate) struct FlatFields<'a, M>(pub(crate) &'a mut M);

/// Writes the fields of `header` into `map`, as `BlockHeader` names, formats and skips
/// them.
pub(crate) fn serialize_block_header_fields<M: SerializeMap>(
    header: &BlockHeader,
    map: &mut M,
) -> Result<(), M::Error> {
    header.serialize(FlatFields(map))
}

/// A `u64` written as `serde_utils::u64::hex_str` writes it.
pub(crate) struct HexU64(pub(crate) u64);

impl Serialize for HexU64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde_utils::u64::hex_str::serialize(&self.0, serializer)
    }
}

/// An `Option<u64>` written as `serde_utils::u64::hex_str_opt` writes it.
pub(crate) struct HexU64Opt(pub(crate) Option<u64>);

impl Serialize for HexU64Opt {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde_utils::u64::hex_str_opt::serialize(&self.0, serializer)
    }
}

/// Bytes written as `serde_utils::bytes` writes them, `0x` and lowercase hex, encoded piece by
/// piece on the stack rather than into a string of their own.
pub(crate) struct HexBytes<'a>(pub(crate) &'a [u8]);

impl fmt::Display for HexBytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const PIECE: usize = 128;
        f.write_str("0x")?;
        let mut buf = [0u8; 2 * PIECE];
        for piece in self.0.chunks(PIECE) {
            let hex = buf.get_mut(..2 * piece.len()).ok_or(fmt::Error)?;
            hex::encode_to_slice(piece, hex).map_err(|_| fmt::Error)?;
            f.write_str(std::str::from_utf8(hex).map_err(|_| fmt::Error)?)?;
        }
        Ok(())
    }
}

impl Serialize for HexBytes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// What an iterator yields, written as a list without collecting it first.
pub(crate) struct ListOf<I>(pub(crate) I);

impl<I: Iterator<Item: Serialize> + Clone> Serialize for ListOf<I> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.clone())
    }
}

fn not_flattened<E: Error>(what: &str) -> E {
    E::custom(format_args!(
        "only structs and maps can be inlined, not {what}"
    ))
}

impl<'a, M: SerializeMap> Serializer for FlatFields<'a, M> {
    type Ok = ();
    type Error = M::Error;
    type SerializeSeq = Impossible<(), M::Error>;
    type SerializeTuple = Impossible<(), M::Error>;
    type SerializeTupleStruct = Impossible<(), M::Error>;
    type SerializeTupleVariant = Impossible<(), M::Error>;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Impossible<(), M::Error>;

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Ok(self)
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(self)
    }

    fn serialize_bool(self, _: bool) -> Result<(), Self::Error> {
        Err(not_flattened("a bool"))
    }

    fn serialize_i8(self, _: i8) -> Result<(), Self::Error> {
        Err(not_flattened("an integer"))
    }

    fn serialize_i16(self, _: i16) -> Result<(), Self::Error> {
        Err(not_flattened("an integer"))
    }

    fn serialize_i32(self, _: i32) -> Result<(), Self::Error> {
        Err(not_flattened("an integer"))
    }

    fn serialize_i64(self, _: i64) -> Result<(), Self::Error> {
        Err(not_flattened("an integer"))
    }

    fn serialize_u8(self, _: u8) -> Result<(), Self::Error> {
        Err(not_flattened("an integer"))
    }

    fn serialize_u16(self, _: u16) -> Result<(), Self::Error> {
        Err(not_flattened("an integer"))
    }

    fn serialize_u32(self, _: u32) -> Result<(), Self::Error> {
        Err(not_flattened("an integer"))
    }

    fn serialize_u64(self, _: u64) -> Result<(), Self::Error> {
        Err(not_flattened("an integer"))
    }

    fn serialize_f32(self, _: f32) -> Result<(), Self::Error> {
        Err(not_flattened("a float"))
    }

    fn serialize_f64(self, _: f64) -> Result<(), Self::Error> {
        Err(not_flattened("a float"))
    }

    fn serialize_char(self, _: char) -> Result<(), Self::Error> {
        Err(not_flattened("a char"))
    }

    fn serialize_str(self, _: &str) -> Result<(), Self::Error> {
        Err(not_flattened("a string"))
    }

    fn serialize_bytes(self, _: &[u8]) -> Result<(), Self::Error> {
        Err(not_flattened("bytes"))
    }

    fn serialize_none(self) -> Result<(), Self::Error> {
        Err(not_flattened("an option"))
    }

    fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<(), Self::Error> {
        Err(not_flattened("an option"))
    }

    fn serialize_unit(self) -> Result<(), Self::Error> {
        Err(not_flattened("a unit"))
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Self::Error> {
        Err(not_flattened("a unit struct"))
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<(), Self::Error> {
        Err(not_flattened("an enum variant"))
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), Self::Error> {
        Err(not_flattened("an enum variant"))
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Err(not_flattened("a sequence"))
    }

    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Err(not_flattened("a tuple"))
    }

    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Err(not_flattened("a tuple struct"))
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Err(not_flattened("an enum variant"))
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Err(not_flattened("an enum variant"))
    }
}

impl<M: SerializeMap> SerializeStruct for FlatFields<'_, M> {
    type Ok = ();
    type Error = M::Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        self.0.serialize_entry(key, value)
    }

    fn end(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl<M: SerializeMap> SerializeMap for FlatFields<'_, M> {
    type Ok = ();
    type Error = M::Error;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Self::Error> {
        self.0.serialize_key(key)
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.0.serialize_value(value)
    }

    fn serialize_entry<K: ?Sized + Serialize, V: ?Sized + Serialize>(
        &mut self,
        key: &K,
        value: &V,
    ) -> Result<(), Self::Error> {
        self.0.serialize_entry(key, value)
    }

    fn end(self) -> Result<(), Self::Error> {
        Ok(())
    }
}
