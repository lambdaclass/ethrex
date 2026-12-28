//! How numbers and addresses are written in messages: as `0x` hex, and signed numbers as decimal
//! text, which JavaScript's `BigInt` reads too. JSON's own numbers lose digits in many readers.
//! For `#[serde(with = "wire")]`.

use ruint::aliases::U256;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned, de::Error};

pub(crate) trait Wire: Sized {
    type Text: Serialize + DeserializeOwned;
    fn write(&self) -> Self::Text;
    fn read(text: Self::Text) -> Option<Self>;
}

pub(crate) fn serialize<T: Wire, S: Serializer>(value: &T, to: S) -> Result<S::Ok, S::Error> {
    value.write().serialize(to)
}

pub(crate) fn deserialize<'de, T: Wire, D: Deserializer<'de>>(from: D) -> Result<T, D::Error> {
    T::read(T::Text::deserialize(from)?).ok_or_else(|| D::Error::custom("not a valid number"))
}

/// The digits after `0x`, if there are any and nothing else.
fn digits(text: &str) -> Option<&str> {
    let digits = text.strip_prefix("0x")?;
    let fine = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit());
    fine.then_some(digits)
}

macro_rules! hex_number {
    ($($t:ty),*) => {$(
        impl Wire for $t {
            type Text = String;
            fn write(&self) -> String {
                format!("{self:#x}")
            }
            fn read(text: String) -> Option<Self> {
                <$t>::from_str_radix(digits(&text)?, 16).ok()
            }
        }
    )*};
}
hex_number!(u64, u128, U256);

/// As they are: all below 2^53.
macro_rules! small_number {
    ($($t:ty),*) => {$(
        impl Wire for $t {
            type Text = $t;
            fn write(&self) -> $t {
                *self
            }
            fn read(number: $t) -> Option<$t> {
                Some(number)
            }
        }
    )*};
}
small_number!(u32, i32);

impl Wire for i128 {
    type Text = String;
    fn write(&self) -> String {
        self.to_string()
    }
    fn read(text: String) -> Option<Self> {
        text.parse().ok()
    }
}

impl<const N: usize> Wire for [u8; N] {
    type Text = String;
    fn write(&self) -> String {
        use std::fmt::Write;
        let mut text = String::with_capacity(2 + 2 * N);
        text.push_str("0x");
        for byte in self {
            let _ = write!(text, "{byte:02x}");
        }
        text
    }
    fn read(text: String) -> Option<Self> {
        let digits = digits(&text)?;
        if digits.len() != 2 * N {
            return None;
        }
        let mut bytes = [0; N];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(digits.get(2 * i..2 * i + 2)?, 16).ok()?;
        }
        Some(bytes)
    }
}

impl<T: Wire> Wire for Option<T> {
    type Text = Option<T::Text>;
    fn write(&self) -> Self::Text {
        self.as_ref().map(T::write)
    }
    fn read(text: Self::Text) -> Option<Self> {
        match text {
            Some(text) => T::read(text).map(Some),
            None => Some(None),
        }
    }
}

impl<T: Wire> Wire for Vec<T> {
    type Text = Vec<T::Text>;
    fn write(&self) -> Self::Text {
        self.iter().map(T::write).collect()
    }
    fn read(text: Self::Text) -> Option<Self> {
        text.into_iter().map(T::read).collect()
    }
}

macro_rules! two {
    ($($t:ty),*) => {$(
        impl Wire for [$t; 2] {
            type Text = [<$t as Wire>::Text; 2];
            fn write(&self) -> Self::Text {
                [self[0].write(), self[1].write()]
            }
            fn read([a, b]: Self::Text) -> Option<Self> {
                Some([<$t>::read(a)?, <$t>::read(b)?])
            }
        }
    )*};
}
two!(u128, (u128, u128), Vec<(u128, u128)>, Vec<(u128, u32)>);

impl<A: Wire, B: Wire> Wire for (A, B) {
    type Text = (A::Text, B::Text);
    fn write(&self) -> Self::Text {
        (self.0.write(), self.1.write())
    }
    fn read((a, b): Self::Text) -> Option<Self> {
        Some((A::read(a)?, B::read(b)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_survive_and_nonsense_does_not() {
        assert_eq!(u128::read(u128::MAX.write()), Some(u128::MAX));
        assert_eq!(U256::read(U256::MAX.write()), Some(U256::MAX));
        assert_eq!(i128::read(i128::MIN.write()), Some(i128::MIN));
        assert_eq!(0u128.write(), "0x0");
        assert_eq!(<[u8; 2]>::read([1u8, 0xab].write()), Some([1, 0xab]));
        for bad in ["", "0x", "12", "0x+1", "0x1g", "0x1_0"] {
            assert_eq!(u128::read(bad.to_owned()), None, "{bad}");
            assert_eq!(U256::read(bad.to_owned()), None, "{bad}");
        }
        assert_eq!(<[u8; 2]>::read("0x1".to_owned()), None);
        assert_eq!(<[u8; 2]>::read("0x+1+2".to_owned()), None);
    }
}
