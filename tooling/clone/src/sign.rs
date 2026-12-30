//! Publisher signatures over snapshots. A signature covers the ID of the directory manifest, and
//! the hashes in the manifests cover every byte of every file. It also covers the first block
//! whose body and receipts the publisher checked, the chain configuration and the data epoch.
use anyhow::{Context, Result, ensure};
use ethrex_common::types::ChainConfig;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    str::FromStr,
};

/// Name of the object that holds the signature of a directory manifest.
pub(crate) fn object_name(manifest: &str) -> String {
    format!("{manifest}.sig")
}

/// What a publisher states about a snapshot. The signature covers the exact bytes of this as JSON.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Statement {
    pub(crate) manifest: String,
    /// First block whose body and receipts were checked.
    pub(crate) history_from: u64,
    pub(crate) chain_config: ChainConfig,
    /// The data epoch in the publisher's node record. A node of another epoch discards such data.
    pub(crate) data_epoch: Option<String>,
    /// Whether the publisher's node knew the snapshot's block to be final. Older statements do not
    /// say it.
    #[serde(default)]
    pub(crate) finalized: bool,
}

/// Keeps signatures from being valid for anything else.
const CONTEXT: &str = "ethrex clone snapshot v2\n";

pub(crate) struct Signer(Ed25519KeyPair);

impl Signer {
    /// Read an unencrypted PKCS#8 PEM key, as `openssl genpkey -algorithm ed25519` writes it.
    pub(crate) fn read(path: &Path) -> Result<Self> {
        let mut text = String::new();
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        ensure!(
            file.metadata()?.mode() & 0o077 == 0,
            "other users can access {}, run chmod 600 on it",
            path.display()
        );
        file.take(64 * 1024).read_to_string(&mut text)?;
        // Neither error may quote the key.
        let key = pem::parse(text)
            .ok()
            .filter(|key| key.tag() == "PRIVATE KEY")
            .and_then(|key| Ed25519KeyPair::from_pkcs8_maybe_unchecked(key.contents()).ok())
            .context("the signing key is not an unencrypted Ed25519 key in PKCS#8 PEM format")?;
        Ok(Self(key))
    }

    /// A key that no publisher has.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        Self(Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap())
    }

    pub(crate) fn public_key(&self) -> String {
        hex::encode(self.0.public_key())
    }

    /// Write the signature object of a manifest next to it: the signature in hexadecimal on the
    /// first line, the statement on the second.
    pub(crate) fn sign(&self, objects: &Path, statement: &Statement) -> Result<()> {
        let text = serde_json::to_string(statement)?;
        let signature = self.0.sign(format!("{CONTEXT}{text}").as_bytes());
        let mut file = tempfile::NamedTempFile::new_in(objects)?;
        write!(file, "{}\n{text}\n", hex::encode(signature))?;
        file.as_file().sync_all()?;
        file.persist(objects.join(object_name(&statement.manifest)))?;
        Ok(File::open(objects)?.sync_all()?)
    }
}

/// The public key of a publisher whose files are used as they are.
#[derive(Clone, Debug)]
pub(crate) struct TrustedKey([u8; 32]);

impl FromStr for TrustedKey {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let mut key = [0; 32];
        hex::decode_to_slice(text, &mut key)
            .map_err(|_| "expected an Ed25519 public key of 64 hexadecimal digits".to_owned())?;
        Ok(Self(key))
    }
}

impl std::fmt::Display for TrustedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// The parts of a signature object that is complete and about `manifest`: the signature, the text that it
/// covers, and the statement in that. [`TrustedKey::check`] tells whether it is valid.
pub(crate) fn parse<'a>(
    manifest: &str,
    object: &'a [u8],
) -> Option<([u8; 64], &'a str, Statement)> {
    let (hexadecimal, text) = std::str::from_utf8(object).ok()?.split_once('\n')?;
    let text = text.strip_suffix('\n')?;
    let mut signature = [0; 64];
    hex::decode_to_slice(hexadecimal, &mut signature).ok()?;
    let statement: Statement = serde_json::from_str(text).ok()?;
    (statement.manifest == manifest).then_some((signature, text, statement))
}

impl TrustedKey {
    /// The statement in `object`, the contents of a signature object, if this key signed it and it
    /// is about `manifest`.
    pub(crate) fn check(&self, manifest: &str, object: &[u8]) -> Option<Statement> {
        let (signature, text, statement) = parse(manifest, object)?;
        UnparsedPublicKey::new(&ED25519, self.0)
            .verify(format!("{CONTEXT}{text}").as_bytes(), &signature)
            .ok()?;
        Some(statement)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    /// Example key of RFC 8410, section 10.3.
    const KEY: &str = "-----BEGIN PRIVATE KEY-----
MC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC
-----END PRIVATE KEY-----
";
    const PUBLIC: &str = "19bf44096984cdfe8541bac167dc3b96c85086aa30b6b6cb0c5c38ad703166e1";

    #[test]
    fn signatures_bind_the_key_and_the_manifest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("key.pem");
        let write = |text: &str, mode| {
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))
        };
        write(KEY, 0o640)?;
        assert!(Signer::read(&path).is_err());
        write(&KEY.replace("PRIVATE KEY", "PUBLIC KEY"), 0o600)?;
        assert!(Signer::read(&path).is_err());
        write("MC4CAQAwBQYDK2VwBCIEINTuctv5E1hK", 0o600)?;
        assert!(Signer::read(&path).is_err());
        write(KEY, 0o600)?;
        let signer = Signer::read(&path)?;
        assert_eq!(signer.public_key(), PUBLIC);

        let id = "ab".repeat(32);
        let statement = || Statement {
            manifest: id.clone(),
            history_from: 123,
            chain_config: ChainConfig {
                chain_id: 5,
                ..Default::default()
            },
            data_epoch: Some("epoch".into()),
            finalized: true,
        };
        signer.sign(dir.path(), &statement())?;
        let object = fs::read_to_string(dir.path().join(object_name(&id)))?;
        let key: TrustedKey = PUBLIC.parse().map_err(anyhow::Error::msg)?;
        assert_eq!(key.check(&id, object.as_bytes()), Some(statement()));
        assert_eq!(key.check(&"ac".repeat(32), object.as_bytes()), None);
        let flipped = if object.starts_with('0') { "1" } else { "0" };
        for wrong in [
            object.replace(":123", ":12"),
            object.replace("\"epoch\"", "null"),
            object.replace("true", "false"),
            object.replace("\"chainId\":5", "\"chainId\":6"),
            format!("{flipped}{}", &object[1..]),
            object[..128].to_owned(),
            object[..129].to_owned(),
            object[2..].to_owned(),
            object.trim_end().to_owned(),
            String::new(),
            "\n".into(),
        ] {
            assert_ne!(wrong, object);
            assert_eq!(key.check(&id, wrong.as_bytes()), None, "{wrong}");
        }
        let old = object.replace(",\"finalized\":true", "");
        let text = old.split_once('\n').context("two lines")?.1.trim_end();
        let signature = signer.0.sign(format!("{CONTEXT}{text}").as_bytes());
        let old = format!("{}\n{text}\n", hex::encode(signature));
        let found = key
            .check(&id, old.as_bytes())
            .context("an older statement")?;
        assert!(!found.finalized);
        let other: TrustedKey = "11".repeat(32).parse().map_err(anyhow::Error::msg)?;
        assert_eq!(other.check(&id, object.as_bytes()), None);
        for wrong in ["", "11", &"zz".repeat(32), &"11".repeat(33)] {
            assert!(wrong.parse::<TrustedKey>().is_err());
        }
        Ok(())
    }
}
