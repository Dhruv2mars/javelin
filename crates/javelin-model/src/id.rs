use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

fn write_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for byte in bytes {
        write!(f, "{byte:02x}")?;
    }
    Ok(())
}

fn parse_hex<const N: usize>(value: &str, what: &str) -> Result<[u8; N]> {
    let digits = value.as_bytes();
    if digits.len() != N * 2
        || !digits
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return Err(Error::Invalid(format!(
            "{what} must be {} lowercase hex digits",
            N * 2
        )));
    }
    let nibble = |b: u8| {
        if b.is_ascii_digit() {
            b - b'0'
        } else {
            b - b'a' + 10
        }
    };
    let mut bytes = [0; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = nibble(digits[i * 2]) << 4 | nibble(digits[i * 2 + 1]);
    }
    Ok(bytes)
}

macro_rules! hex_id {
    ($name:ident, $len:literal, $what:literal) => {
        impl $name {
            pub const LEN: usize = $len;

            pub const fn from_bytes(bytes: [u8; $len]) -> Self {
                Self(bytes)
            }

            pub const fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }

            pub fn parse(value: &str) -> Result<Self> {
                parse_hex(value, $what).map(Self)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(&self.0, f)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "("))?;
                write_hex(&self.0, f)?;
                write!(f, ")")
            }
        }

        impl std::str::FromStr for $name {
            type Err = Error;
            fn from_str(value: &str) -> Result<Self> {
                Self::parse(value)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                Self::parse(&text).map_err(serde::de::Error::custom)
            }
        }
    };
}

macro_rules! random_id {
    ($name:ident, $what:literal) => {
        hex_id!($name, 16, $what);

        impl $name {
            /// A fresh ID from the operating system's CSPRNG. Fails only if the OS gives no
            /// randomness, which nothing can work around.
            pub fn generate() -> Result<Self> {
                let mut bytes = [0; 16];
                getrandom::fill(&mut bytes)
                    .map_err(|error| Error::Invalid(format!("no OS randomness: {error}")))?;
                Ok(Self(bytes))
            }
        }
    };
}

/// The name of a file's content: the SHA-256 of its bytes, with no prefix or kind tag
/// (vcs.md section 2, "Identity and hashes"). A chunk of a large file is named the same way.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ContentId([u8; 32]);

hex_id!(ContentId, 32, "content ID");

impl ContentId {
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    /// Checks bytes read by this ID. Hashes are verified on every read and every transfer.
    pub fn verify(&self, bytes: &[u8]) -> Result<()> {
        let actual = Self::of(bytes);
        if actual == *self {
            Ok(())
        } else {
            Err(Error::HashMismatch {
                expected: *self,
                actual,
            })
        }
    }
}

/// A folder node of a prolly tree: the SHA-256 of the node's canonical bytes, which begin with
/// their own domain tag, so a node never shares an ID with a file by accident of format.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct NodeId([u8; 32]);

hex_id!(NodeId, 32, "node ID");

impl NodeId {
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }
}

/// A version's identity: the hash over its covered fields (vcs.md section 2). Computed by
/// `VersionRecord::hash`; a record names its predecessor by this.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct VersionHash([u8; 32]);

hex_id!(VersionHash, 32, "version hash");

/// The hash of one session record, as the capture side names it. The model only carries it.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SessionRecordId([u8; 32]);

hex_id!(SessionRecordId, 32, "session record ID");

/// A Layer: random 128-bit, generated by the client, so create works offline.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct LayerId([u8; 16]);
random_id!(LayerId, "Layer ID");

/// One action (a Publish, a batch, a queued request). A retry with the same ID returns the
/// first result, at any later time.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ActionId([u8; 16]);
random_id!(ActionId, "action ID");

/// One machine's identity towards a node. One device writes a Layer at a time.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct DeviceId([u8; 16]);
random_id!(DeviceId, "device ID");

/// A record's place in one Layer's save log. Positions start at 1 and rise by one per record;
/// 0 is "before the first record" (nothing acknowledged, an empty log).
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Position(pub u64);

impl Position {
    pub const ZERO: Self = Self(0);

    pub const fn get(self) -> u64 {
        self.0
    }

    pub const fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_content_id_is_the_plain_sha256_of_the_bytes() {
        assert_eq!(
            ContentId::of(b"").to_string(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            ContentId::of(b"abc").to_string(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verify_names_both_hashes_on_a_mismatch() {
        let id = ContentId::of(b"abc");
        assert_eq!(id.verify(b"abc"), Ok(()));
        assert_eq!(
            id.verify(b"abd"),
            Err(Error::HashMismatch {
                expected: id,
                actual: ContentId::of(b"abd")
            })
        );
    }

    #[test]
    fn ids_round_trip_through_text_and_json() {
        let content = ContentId::of(b"x");
        assert_eq!(ContentId::parse(&content.to_string()), Ok(content));
        let layer = LayerId::generate().unwrap();
        assert_eq!(layer.to_string().len(), 32);
        let json = serde_json::to_string(&layer).unwrap();
        assert_eq!(serde_json::from_str::<LayerId>(&json).unwrap(), layer);
        assert_eq!(serde_json::to_string(&Position(7)).unwrap(), "7");
    }

    #[test]
    fn malformed_ids_are_refused() {
        for bad in [
            "",
            "abc",
            "E3B0",
            &"g".repeat(64),
            &"a".repeat(63),
            &"a".repeat(65),
        ] {
            assert!(ContentId::parse(bad).is_err(), "{bad:?}");
        }
        assert!(LayerId::parse(&"a".repeat(64)).is_err());
        assert!(serde_json::from_str::<ActionId>("\"zz\"").is_err());
    }

    #[test]
    fn generated_ids_differ() {
        assert_ne!(LayerId::generate().unwrap(), LayerId::generate().unwrap());
        assert_ne!(DeviceId::generate().unwrap(), DeviceId::generate().unwrap());
    }
}
