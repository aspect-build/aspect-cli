//! The CLI that wrote an archive, stored inside the archive so that runners
//! restore it with that same CLI.
//!
//! The archiver uploads its own executable as [`BINARY`] and describes it in
//! [`METADATA`], with its release's signature, before any pointer names the
//! archive. CI jobs can write the bucket and the restore
//! runs as root, so a restore runs a stored CLI only when
//! [`StoredCli::verify`] finds the description signed by a release key, and
//! [`fetch`] then checks the download against the signed digest.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use futures_util::StreamExt;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::layout::archive_prefix;
use crate::restore::hex;
use crate::store::{MAX_SMALL_OBJECT, Store};
use crate::{Error, Result};

pub const BINARY: &str = "aspect-cli";
pub const METADATA: &str = "aspect-cli.json";
/// A download stops here, well above any CLI's size, so a planted object
/// cannot fill the disk before its digest is checked.
pub const MAX_BYTES: u64 = 512 << 20;

/// The public keys of the Ed25519 keys that sign releases. The release
/// workflow checks every signature it makes against these files.
const RELEASE_KEY_PEMS: [&str; 1] = [include_str!("../../../release_keys/release-signing-1.pub")];

/// The release keys, as raw Ed25519 public keys.
pub fn release_keys() -> Vec<[u8; 32]> {
    RELEASE_KEY_PEMS
        .iter()
        .map(|pem| parse_public_key(pem).expect("a release key is an Ed25519 public key"))
        .collect()
}

/// The raw key in a PEM `PUBLIC KEY` holding an Ed25519 key.
fn parse_public_key(pem: &str) -> Option<[u8; 32]> {
    // The DER of an Ed25519 SubjectPublicKeyInfo up to the 32 key bytes.
    const PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = BASE64.decode(body).ok()?;
    let key = der.strip_prefix(PREFIX.as_slice())?;
    key.try_into().ok()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCli {
    /// The CLI's version as it reports it, without build metadata, such as
    /// `2026.38.1`, or `2026.38.1-pre` for a pre-release. Its release is
    /// tagged `v<version>`, except that the pre-releases `v2026.50.26-pre`
    /// and `v2026.51.7-pre` report their version without `-pre`.
    pub version: String,
    /// The release target, as in the release asset names.
    pub target: String,
    /// Lowercase hex SHA-256 of [`BINARY`].
    pub sha256: String,
    /// Base64 Ed25519 signature of [`StoredCli::signed_message`] by a release
    /// key, when the CLI is a release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl StoredCli {
    /// Describes `data`, the unsigned executable of CLI `version` for `target`.
    pub fn of(data: &[u8], version: &str, target: &str) -> Self {
        Self {
            version: version.to_string(),
            target: target.to_string(),
            sha256: hex(&Sha256::digest(data)),
            signature: None,
        }
    }

    /// This description with `signature`, a raw Ed25519 signature.
    pub fn with_signature(self, signature: &[u8]) -> Self {
        Self {
            signature: Some(BASE64.encode(signature)),
            ..self
        }
    }

    /// What a release signs for each binary: its version, target and digest.
    pub fn signed_message(&self) -> String {
        format!(
            "aspect-cli {} {} {}",
            self.version, self.target, self.sha256
        )
    }

    /// Ok when [`Self::signature`] is one of `keys`' signatures of
    /// [`Self::signed_message`].
    pub fn verify(&self, keys: &[[u8; 32]]) -> Result<()> {
        let signature = self
            .signature
            .as_deref()
            .ok_or_else(|| Error::Invalid("it has no release signature".into()))?;
        let signature = BASE64
            .decode(signature)
            .map_err(|_| Error::Invalid("its signature is not base64".into()))?;
        let message = self.signed_message();
        if keys.iter().any(|key| {
            UnparsedPublicKey::new(&ED25519, key)
                .verify(message.as_bytes(), &signature)
                .is_ok()
        }) {
            Ok(())
        } else {
            Err(Error::Invalid(
                "its signature is not a release key's".into(),
            ))
        }
    }
}

/// The release target of this build when it is one runners use.
pub fn runner_target() -> Option<String> {
    cfg!(target_os = "linux").then(|| format!("{}-unknown-linux-musl", std::env::consts::ARCH))
}

/// Uploads `data`, the executable `cli` describes, into archive `version`,
/// then the description.
pub async fn store<S: Store>(
    store: &S,
    version: &str,
    cli: &StoredCli,
    data: Vec<u8>,
) -> Result<()> {
    let prefix = archive_prefix(version);
    store
        .put(&format!("{prefix}{BINARY}"), Bytes::from(data))
        .await?;
    let metadata = serde_json::to_vec(cli).map_err(|e| Error::Invalid(e.to_string()))?;
    store
        .put(&format!("{prefix}{METADATA}"), Bytes::from(metadata))
        .await
}

/// The CLI stored in archive `version`; `None` when the archive has none.
pub async fn stored<S: Store>(store: &S, version: &str) -> Result<Option<StoredCli>> {
    let key = format!("{}{METADATA}", archive_prefix(version));
    let Some(bytes) = store.get_at_most(&key, MAX_SMALL_OBJECT).await? else {
        return Ok(None);
    };
    let cli: StoredCli =
        serde_json::from_slice(&bytes).map_err(|e| Error::Invalid(format!("{key}: {e}")))?;
    if parse_digest(&cli.sha256).as_deref() != Some(cli.sha256.as_str()) {
        return Err(Error::Invalid(format!(
            "{key}: sha256 {:?} is not a lowercase hex SHA-256",
            cli.sha256
        )));
    }
    // Both are logged at boot and are fields of the signed message.
    for (field, value) in [("version", &cli.version), ("target", &cli.target)] {
        if value.is_empty() || value.len() > 128 || !value.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::Invalid(format!(
                "{key}: {field} {value:?} is not printable ASCII without spaces"
            )));
        }
    }
    Ok(Some(cli))
}

/// Downloads archive `version`'s stored CLI to `dest` as an executable,
/// unless its SHA-256 is not `sha256` or it exceeds [`MAX_BYTES`], in which
/// case `dest` is removed.
pub async fn fetch<S: Store>(store: &S, version: &str, sha256: &str, dest: &Path) -> Result<()> {
    fetch_at_most(store, version, sha256, dest, MAX_BYTES).await
}

async fn fetch_at_most<S: Store>(
    store: &S,
    version: &str,
    sha256: &str,
    dest: &Path,
    limit: u64,
) -> Result<()> {
    let key = format!("{}{BINARY}", archive_prefix(version));
    let result = download(store, &key, sha256, dest, limit).await;
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

async fn download<S: Store>(
    store: &S,
    key: &str,
    sha256: &str,
    dest: &Path,
    limit: u64,
) -> Result<()> {
    let mut file = std::fs::File::create(dest).map_err(Error::fs("create", dest))?;
    let mut hasher = Sha256::new();
    let mut stream = store.get_stream(key).await?;
    let mut size = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        size += chunk.len() as u64;
        if size > limit {
            return Err(Error::Invalid(format!(
                "{key} is larger than {limit} bytes"
            )));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).map_err(Error::fs("write", dest))?;
    }
    let actual = hex(&hasher.finalize());
    if actual != sha256 {
        return Err(Error::Digest {
            key: key.to_string(),
            algorithm: "sha256",
            expected: sha256.to_string(),
            actual,
        });
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o755))
        .map_err(Error::fs("chmod", dest))?;
    file.sync_all().map_err(Error::fs("sync", dest))?;
    Ok(())
}

/// `text`'s first field in lowercase, when that is 64 hex digits.
fn parse_digest(text: &str) -> Option<String> {
    let digest = text.split_whitespace().next()?;
    (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| digest.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::store::LocalStore;

    #[tokio::test]
    async fn stores_and_fetches_a_cli() {
        let scratch = tempfile::tempdir().unwrap();
        let exe = scratch.path().join("exe");
        fs::write(&exe, b"binary").unwrap();
        let store = LocalStore::new(scratch.path().join("bucket"));

        assert_eq!(stored(&store, "100").await.unwrap(), None);
        let cli = store_cli(&store, &exe).await;
        assert_eq!(
            cli,
            StoredCli {
                version: "2026.1.2".into(),
                target: "x86_64-unknown-linux-musl".into(),
                sha256: hex(&Sha256::digest(b"binary")),
                signature: Some("c2lnbmF0dXJl".into()),
            }
        );
        assert_eq!(stored(&store, "100").await.unwrap(), Some(cli.clone()));

        let dest = scratch.path().join("fetched");
        fetch(&store, "100", &cli.sha256, &dest).await.unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"binary");
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[tokio::test]
    async fn a_digest_mismatch_leaves_no_file() {
        let scratch = tempfile::tempdir().unwrap();
        let exe = scratch.path().join("exe");
        fs::write(&exe, b"binary").unwrap();
        let store = LocalStore::new(scratch.path().join("bucket"));
        store_cli(&store, &exe).await;

        let dest = scratch.path().join("fetched");
        let error = fetch(&store, "100", &"0".repeat(64), &dest)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Digest { .. }), "{error}");
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn an_oversized_cli_leaves_no_file() {
        let scratch = tempfile::tempdir().unwrap();
        let exe = scratch.path().join("exe");
        fs::write(&exe, b"binary").unwrap();
        let store = LocalStore::new(scratch.path().join("bucket"));
        let cli = store_cli(&store, &exe).await;

        let dest = scratch.path().join("fetched");
        let error = fetch_at_most(&store, "100", &cli.sha256, &dest, 5)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("is larger than 5 bytes"),
            "{error}"
        );
        assert!(!dest.exists());
        fetch_at_most(&store, "100", &cli.sha256, &dest, 6)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_malformed_digest_is_invalid() {
        let scratch = tempfile::tempdir().unwrap();
        let store = LocalStore::new(scratch.path().join("bucket"));
        let key = format!("{}{METADATA}", archive_prefix("100"));
        store
            .put(
                &key,
                Bytes::from_static(br#"{"version":"1","target":"t","sha256":"ABC"}"#),
            )
            .await
            .unwrap();
        assert!(matches!(
            stored(&store, "100").await,
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn parses_a_digest() {
        let digest = "c724fe11d87111e8feb3de536efbdf18e02ef27b2d4dc4aaa4bc1e14cfcc7024";
        assert_eq!(
            parse_digest(&format!(
                "{digest}  bazel-out/k8-opt/bin/crates/aspect-cli/aspect-cli-x86_64-unknown-linux-musl\n"
            )),
            Some(digest.to_string())
        );
        assert_eq!(
            parse_digest(&digest.to_uppercase()),
            Some(digest.to_string())
        );
        assert_eq!(parse_digest("Not Found"), None);
        assert_eq!(parse_digest(""), None);
        assert_eq!(parse_digest(&digest[1..]), None);
    }

    async fn store_cli(store: &LocalStore, exe: &Path) -> StoredCli {
        let data = fs::read(exe).unwrap();
        let mut cli = StoredCli::of(&data, "2026.1.2", "x86_64-unknown-linux-musl");
        cli.signature = Some("c2lnbmF0dXJl".into());
        super::store(store, "100", &cli, data).await.unwrap();
        cli
    }

    #[tokio::test]
    async fn an_unsigned_description_reads_without_a_signature() {
        let scratch = tempfile::tempdir().unwrap();
        let store = LocalStore::new(scratch.path().join("bucket"));
        let key = format!("{}{METADATA}", archive_prefix("100"));
        let digest = "a".repeat(64);
        let json = format!(r#"{{"version":"1","target":"t","sha256":"{digest}"}}"#);
        store.put(&key, Bytes::from(json)).await.unwrap();
        let cli = stored(&store, "100").await.unwrap().unwrap();
        assert_eq!(cli.signature, None);
        assert!(
            !String::from_utf8(serde_json::to_vec(&cli).unwrap())
                .unwrap()
                .contains("signature")
        );
    }

    #[tokio::test]
    async fn refuses_a_description_whose_version_or_target_is_not_printable() {
        let scratch = tempfile::tempdir().unwrap();
        let store = LocalStore::new(scratch.path().join("bucket"));
        let key = format!("{}{METADATA}", archive_prefix("100"));
        let digest = "a".repeat(64);
        for (version, target) in [
            ("1\n[WARMING ERROR] forged", "t"),
            ("1", "t t"),
            ("", "t"),
            ("1", "\u{1b}[31m"),
        ] {
            let json = serde_json::json!({"version": version, "target": target, "sha256": digest});
            store
                .put(&key, Bytes::from(json.to_string()))
                .await
                .unwrap();
            let err = stored(&store, "100").await.unwrap_err().to_string();
            assert!(err.contains("not printable"), "{err}");
            assert!(!err.contains('\n') && !err.contains('\u{1b}'), "{err}");
        }
        store
            .put(&key, Bytes::from(vec![b' '; 65 << 10]))
            .await
            .unwrap();
        let err = stored(&store, "100").await.unwrap_err().to_string();
        assert!(err.contains("larger than"), "{err}");
    }

    /// A key pair for tests and its raw public key.
    fn key_pair() -> (ring::signature::Ed25519KeyPair, [u8; 32]) {
        use ring::signature::KeyPair;
        let pkcs8 =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let public = pair.public_key().as_ref().try_into().unwrap();
        (pair, public)
    }

    fn signed(pair: &ring::signature::Ed25519KeyPair) -> StoredCli {
        let cli = StoredCli::of(b"binary", "2026.1.2", "x86_64-unknown-linux-musl");
        let signature = pair.sign(cli.signed_message().as_bytes());
        cli.with_signature(signature.as_ref())
    }

    #[test]
    fn verifies_a_release_keys_signature_of_the_version_target_and_digest() {
        let (pair, public) = key_pair();
        let (_, other) = key_pair();
        let cli = signed(&pair);
        assert_eq!(
            cli.signed_message(),
            format!(
                "aspect-cli 2026.1.2 x86_64-unknown-linux-musl {}",
                hex(&Sha256::digest(b"binary"))
            )
        );
        cli.verify(&[other, public]).unwrap();

        let refused = |cli: &StoredCli, keys: &[[u8; 32]], why: &str| {
            let error = cli.verify(keys).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        };
        refused(&cli, &[other], "is not a release key's");
        refused(&cli, &[], "is not a release key's");
        for change in [
            |c: &mut StoredCli| c.version = "2026.9.9".into(),
            |c: &mut StoredCli| c.target = "aarch64-unknown-linux-musl".into(),
            |c: &mut StoredCli| c.sha256 = "0".repeat(64),
        ] {
            let mut relabeled = cli.clone();
            change(&mut relabeled);
            refused(&relabeled, &[public], "is not a release key's");
        }
        let mut unsigned = cli.clone();
        unsigned.signature = None;
        refused(&unsigned, &[public], "has no release signature");
        let mut garbled = cli.clone();
        garbled.signature = Some("not base64!".into());
        refused(&garbled, &[public], "is not base64");
    }

    /// A signature `openssl pkeyutl -sign -rawin` made with a throwaway key,
    /// as the release workflow signs.
    #[test]
    fn verifies_a_signature_made_as_the_release_workflow_makes_it() {
        let public = "996e5e1e8225f1f1682277a737d60556a0d7dcf3787487c899a2e28e63fd1851";
        let public: [u8; 32] = (0..32)
            .map(|i| u8::from_str_radix(&public[2 * i..2 * i + 2], 16).unwrap())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let cli = StoredCli {
            signature: Some(
                "g1f88OiXRfn3d8b2i25zPQ+BWE9AG7omtIL4KldpEYpcJXGacPU0ORgOVqRvUUrR+j/04jj29eY802gU0Nx3Bw=="
                    .into(),
            ),
            ..StoredCli::of(b"binary", "2026.1.2", "x86_64-unknown-linux-musl")
        };
        cli.verify(&[public]).unwrap();
    }

    #[test]
    fn reads_the_release_keys() {
        let keys = release_keys();
        assert_eq!(keys.len(), RELEASE_KEY_PEMS.len());
        assert_eq!(
            hex(&keys[0]),
            "ad07a3deeb821d3f8ffecfd9537f70c08b7a95f1e35a5c4e4efe17661b6b7c16"
        );
        assert_eq!(parse_public_key("-----BEGIN PUBLIC KEY-----\nAAAA\n"), None);
    }
}
