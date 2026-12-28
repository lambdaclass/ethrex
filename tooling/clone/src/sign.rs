//! Publisher signatures over snapshots. A signature covers the ID of the directory manifest, and
//! the hashes in the manifests cover every byte of every file. It also covers the first block
//! whose body and receipts the publisher checked.
use anyhow::{Context, Result, ensure};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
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

/// The signed text. Its first line keeps signatures from being valid for anything else.
fn message(manifest: &str, history_from: u64) -> String {
    format!("ethrex clone snapshot v1\n{manifest}\nhistory from {history_from}\n")
}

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

    pub(crate) fn public_key(&self) -> String {
        hex::encode(self.0.public_key())
    }

    /// Write the signature of a manifest next to it: 128 hexadecimal digits, a space, and the
    /// first block with checked history.
    pub(crate) fn sign(&self, objects: &Path, manifest: &str, history_from: u64) -> Result<()> {
        let signature = self.0.sign(message(manifest, history_from).as_bytes());
        let mut file = tempfile::NamedTempFile::new_in(objects)?;
        writeln!(file, "{} {history_from}", hex::encode(signature))?;
        file.as_file().sync_all()?;
        file.persist(objects.join(object_name(manifest)))?;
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

impl TrustedKey {
    /// The first block with checked history, if `object`, the contents of a signature object, is
    /// this key's for `manifest`.
    pub(crate) fn check(&self, manifest: &str, object: &[u8]) -> Option<u64> {
        let text = std::str::from_utf8(object).ok()?.trim_ascii_end();
        let (signature, history_from) = text.split_once(' ')?;
        let history_from = history_from.parse().ok()?;
        UnparsedPublicKey::new(&ED25519, self.0)
            .verify(
                message(manifest, history_from).as_bytes(),
                &hex::decode(signature).ok()?,
            )
            .ok()?;
        Some(history_from)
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
        signer.sign(dir.path(), &id, 123)?;
        let signature = fs::read(dir.path().join(object_name(&id)))?;
        let key: TrustedKey = PUBLIC.parse().map_err(anyhow::Error::msg)?;
        assert_eq!(key.check(&id, &signature), Some(123));
        assert_eq!(key.check(&"ac".repeat(32), &signature), None);
        let text = String::from_utf8(signature.clone())?;
        let moved = text.replace(" 123", " 12");
        assert_eq!(key.check(&id, moved.as_bytes()), None);
        let mut changed = signature.clone();
        changed[0] = if changed[0] == b'0' { b'1' } else { b'0' };
        for wrong in [
            &changed[..],
            &signature[..126],
            &signature[..128],
            b"",
            b"\n",
        ] {
            assert_eq!(key.check(&id, wrong), None);
        }
        let other: TrustedKey = "11".repeat(32).parse().map_err(anyhow::Error::msg)?;
        assert_eq!(other.check(&id, &signature), None);
        for wrong in ["", "11", &"zz".repeat(32), &"11".repeat(33)] {
            assert!(wrong.parse::<TrustedKey>().is_err());
        }
        Ok(())
    }
}
