//! The signed release manifest (DIRASH-0073).
//!
//! A release is offered only once it carries two files, uploaded after every
//! binary:
//!
//! - [`MANIFEST_NAME`] lists the version and the sha256 of each platform archive.
//! - [`SIGNATURES_NAME`] carries, per signing key, an Ed25519 **and** an SLH-DSA
//!   signature over the manifest bytes. Both must verify, under the two halves of
//!   the same pinned key.
//!
//! [`verify`] is the only way to get a [`Manifest`], so no caller can read one
//! that was not checked.

pub mod sign;

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slh_dsa::signature::Verifier as _;

/// SLH-DSA-SHA2-128s: 32-byte public keys and 7,856-byte signatures, and the
/// parameter set with the cheapest verification.
pub(crate) type SlhParams = slh_dsa::Sha2_128s;

/// Uploaded last. Its presence is what says a release is complete.
pub const MANIFEST_NAME: &str = "release-manifest.json";
pub const SIGNATURES_NAME: &str = "release-manifest.sig";

/// Every archive a release must carry before it can be signed (D-0002, D-0010).
pub const TARGETS: [&str; 5] = [
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "universal-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
];

const SCHEMA: u32 = 1;

/// Signed in front of the manifest bytes, so a signature made for anything else
/// with the same keys can never pass for a release.
const DOMAIN: &[u8] = b"dira release manifest v1\0";

/// The public keys this build trusts. Rotation is a change to that file; see
/// docs/release-signing.md.
const PINNED: &str = include_str!("../keys/trusted.json");

/// The archive for `target`. The `v` is load-bearing: a 0.x updater asks for
/// `dira-1.0.0-…`, finds nothing, and leaves the 0.x install alone instead of
/// replacing it with an incompatible major (DIRASH-0072).
pub fn archive_name(version: &str, target: &str) -> String {
    let ext = if target.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("dira-v{version}-{target}.{ext}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub target: String,
    pub name: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    schema: u32,
    version: String,
    artifacts: Vec<Artifact>,
}

impl Manifest {
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn artifacts(&self) -> &[Artifact] {
        &self.artifacts
    }

    /// The archive for `target`, or an error naming the target.
    pub fn artifact(&self, target: &str) -> Result<&Artifact> {
        self.artifacts
            .iter()
            .find(|a| a.target == target)
            .with_context(|| format!("release {} has no build for {target}", self.version))
    }

    /// The rules a manifest must meet beyond being signed. The signer applies
    /// them too, so a manifest it writes is one a client accepts.
    fn check(&self, expected_version: &str) -> Result<()> {
        if self.schema != SCHEMA {
            bail!(
                "release manifest schema {} is not one this dira understands",
                self.schema
            );
        }
        semver::Version::parse(&self.version)
            .with_context(|| format!("release manifest version `{}`", self.version))?;
        // An older release's manifest is validly signed too. Without this, serving
        // it under a newer tag would install the old version as an update.
        if self.version != expected_version {
            bail!(
                "the release manifest is for {}, not {expected_version}",
                self.version
            );
        }
        let mut seen = std::collections::HashSet::new();
        for a in &self.artifacts {
            if a.name != archive_name(&self.version, &a.target) {
                bail!(
                    "release manifest names an unexpected file `{}` for {}",
                    a.name,
                    a.target
                );
            }
            if a.sha256.len() != 64 || hex::decode(&a.sha256).is_err() {
                bail!("release manifest has a malformed sha256 for {}", a.name);
            }
            if !seen.insert(&a.target) {
                bail!("release manifest lists {} twice", a.target);
            }
        }
        Ok(())
    }
}

/// One signing key: an Ed25519 half and an SLH-DSA half, always used together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicKey {
    /// Standard base64 of the 32-byte Ed25519 public key.
    pub ed25519: String,
    /// Standard base64 of the 32-byte SLH-DSA-SHA2-128s public key.
    pub slh_dsa: String,
}

impl PublicKey {
    /// Names the key in the signature file. Derived, so it can never disagree
    /// with the key it names.
    pub fn id(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.ed25519.as_bytes());
        h.update(b"\n");
        h.update(self.slh_dsa.as_bytes());
        hex::encode(&h.finalize()[..8])
    }

    fn verify(&self, message: &[u8], sig: &Signature) -> Result<()> {
        let key: [u8; 32] = B64
            .decode(&self.ed25519)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("pinned Ed25519 key is not 32 bytes"))?;
        ed25519_dalek::VerifyingKey::from_bytes(&key)?
            .verify_strict(
                message,
                &ed25519_dalek::Signature::from_slice(&B64.decode(&sig.ed25519)?)?,
            )
            .context("Ed25519 signature does not verify")?;

        let key = slh_dsa::VerifyingKey::<SlhParams>::try_from(&B64.decode(&self.slh_dsa)?[..])
            .map_err(|e| anyhow::anyhow!("pinned SLH-DSA key: {e}"))?;
        let slh = slh_dsa::Signature::<SlhParams>::try_from(&B64.decode(&sig.slh_dsa)?[..])
            .map_err(|e| anyhow::anyhow!("SLH-DSA signature: {e}"))?;
        key.verify(message, &slh)
            .context("SLH-DSA signature does not verify")
    }
}

/// The keys a release may be signed with.
#[derive(Debug, Clone, Default)]
pub struct TrustedKeys(Vec<PublicKey>);

impl TrustedKeys {
    /// The keys compiled into this build.
    pub fn pinned() -> Self {
        // A unit test parses the file, so a bad one never gets this far.
        Self::from_json(PINNED).unwrap_or_default()
    }

    pub fn from_json(json: &str) -> Result<Self> {
        Ok(Self(
            serde_json::from_str(json).context("parse trusted release keys")?,
        ))
    }

    pub fn contains(&self, key: &PublicKey) -> bool {
        self.0.contains(key)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Signature {
    pub key: String,
    pub ed25519: String,
    pub slh_dsa: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SignatureFile {
    pub signatures: Vec<Signature>,
}

pub(crate) fn message(manifest: &[u8]) -> Vec<u8> {
    [DOMAIN, manifest].concat()
}

/// Check `manifest` against `signatures` and return it.
///
/// Fails unless some key in `keys` made both signatures over exactly these bytes
/// and the manifest is a well-formed one for `expected_version`. Nothing in the
/// manifest is parsed before the signatures hold.
pub fn verify(
    manifest: &[u8],
    signatures: &[u8],
    keys: &TrustedKeys,
    expected_version: &str,
) -> Result<Manifest> {
    if keys.0.is_empty() {
        bail!("this build of dira trusts no release signing key, so it cannot verify a release");
    }
    let file: SignatureFile =
        serde_json::from_slice(signatures).context("parse the release signature file")?;
    let message = message(manifest);

    // A release carries one signature per active key, so a client that pins only
    // the outgoing or only the incoming key can check it (rotation).
    let mut failure = None;
    let trusted = file.signatures.iter().any(|sig| {
        let Some(key) = keys.0.iter().find(|k| k.id() == sig.key) else {
            return false;
        };
        match key.verify(&message, sig) {
            Ok(()) => true,
            Err(e) => {
                failure = Some(e);
                false
            }
        }
    });
    if !trusted {
        return Err(match failure {
            Some(e) => e.context("the release signature is not valid"),
            None => anyhow::anyhow!("the release is not signed by a key this dira trusts"),
        });
    }

    let manifest: Manifest = serde_json::from_slice(manifest).context("parse release manifest")?;
    manifest.check(expected_version)?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::sign::{sign_manifest, SecretKey};
    use super::*;
    use std::sync::OnceLock;

    /// Two throwaway keys. SLH-DSA signing is slow in a debug build, so the
    /// tests share them and the signed fixture below.
    fn keys() -> &'static [SecretKey; 2] {
        static KEYS: OnceLock<[SecretKey; 2]> = OnceLock::new();
        KEYS.get_or_init(|| [SecretKey::generate(), SecretKey::generate()])
    }

    fn trust(which: &[&SecretKey]) -> TrustedKeys {
        TrustedKeys(which.iter().map(|k| k.public()).collect())
    }

    fn manifest(version: &str) -> Manifest {
        Manifest {
            schema: SCHEMA,
            version: version.into(),
            artifacts: TARGETS
                .iter()
                .map(|t| Artifact {
                    target: t.to_string(),
                    name: archive_name(version, t),
                    sha256: "ab".repeat(32),
                })
                .collect(),
        }
    }

    /// `1.2.3`, signed by both keys.
    fn signed() -> &'static (Vec<u8>, Vec<u8>) {
        static SIGNED: OnceLock<(Vec<u8>, Vec<u8>)> = OnceLock::new();
        SIGNED.get_or_init(|| {
            let bytes = serde_json::to_vec(&manifest("1.2.3")).unwrap();
            let sig = sign_manifest(&bytes, &keys().iter().collect::<Vec<_>>());
            (bytes, sig)
        })
    }

    fn sign_only_first(m: &Manifest) -> (Vec<u8>, Vec<u8>) {
        let bytes = serde_json::to_vec(m).unwrap();
        let sig = sign_manifest(&bytes, &[&keys()[0]]);
        (bytes, sig)
    }

    fn err(r: Result<Manifest>) -> String {
        format!("{:#}", r.unwrap_err())
    }

    #[test]
    fn the_pinned_key_file_parses() {
        let keys = TrustedKeys::from_json(PINNED).unwrap();
        for k in &keys.0 {
            assert_eq!(B64.decode(&k.ed25519).unwrap().len(), 32);
            assert_eq!(B64.decode(&k.slh_dsa).unwrap().len(), 32);
        }
    }

    #[test]
    fn a_signed_manifest_verifies() {
        let (m, s) = signed();
        let got = verify(m, s, &trust(&[&keys()[0]]), "1.2.3").unwrap();
        assert_eq!(got, manifest("1.2.3"));
        assert!(got.artifact("universal-apple-darwin").is_ok());
        assert!(got.artifact("riscv64gc-unknown-linux-gnu").is_err());
    }

    /// Rotation: a client pinning only the old key and one pinning only the new
    /// key both accept a release signed with both.
    #[test]
    fn a_release_signed_by_two_keys_satisfies_clients_that_pin_either() {
        let (m, s) = signed();
        for k in keys() {
            verify(m, s, &trust(&[k]), "1.2.3").unwrap();
        }
    }

    #[test]
    fn a_tampered_manifest_is_refused() {
        let (m, s) = signed();
        let text = String::from_utf8(m.clone()).unwrap();
        let tampered = text.replacen("abab", "cdcd", 1);
        assert_ne!(text, tampered);
        let e = err(verify(
            tampered.as_bytes(),
            s,
            &trust(&[&keys()[0]]),
            "1.2.3",
        ));
        assert!(e.contains("not valid"), "{e}");
    }

    /// Either signature alone is not enough.
    #[test]
    fn both_signatures_must_verify() {
        let (m, s) = signed();
        let other = sign_only_first(&manifest("9.9.9")).1;
        let other: SignatureFile = serde_json::from_slice(&other).unwrap();
        let trust = trust(&[&keys()[0]]);
        for half in ["ed25519", "slh_dsa"] {
            let mut file: SignatureFile = serde_json::from_slice(s).unwrap();
            file.signatures.truncate(1);
            // A real signature by the same key, over a different manifest.
            if half == "ed25519" {
                file.signatures[0].ed25519 = other.signatures[0].ed25519.clone();
            } else {
                file.signatures[0].slh_dsa = other.signatures[0].slh_dsa.clone();
            }
            let bad = serde_json::to_vec(&file).unwrap();
            assert!(verify(m, &bad, &trust, "1.2.3").is_err(), "{half}");
            // Dropping one is no better than a wrong one.
            let mut value = serde_json::to_value(&file).unwrap();
            value["signatures"][0].as_object_mut().unwrap().remove(half);
            let missing = serde_json::to_vec(&value).unwrap();
            assert!(verify(m, &missing, &trust, "1.2.3").is_err(), "no {half}");
        }
    }

    /// The two halves must belong to one pinned key, not to two of them.
    #[test]
    fn halves_of_two_trusted_keys_do_not_add_up() {
        let (m, s) = signed();
        let mut file: SignatureFile = serde_json::from_slice(s).unwrap();
        file.signatures[0].slh_dsa = file.signatures[1].slh_dsa.clone();
        file.signatures.truncate(1);
        let mixed = serde_json::to_vec(&file).unwrap();
        assert!(verify(m, &mixed, &trust(&[&keys()[0], &keys()[1]]), "1.2.3").is_err());
    }

    #[test]
    fn an_unknown_signer_no_signature_and_no_pinned_key_are_refused() {
        let (m, s) = sign_only_first(&manifest("1.2.3"));
        let e = err(verify(&m, &s, &trust(&[&keys()[1]]), "1.2.3"));
        assert!(e.contains("not signed by a key"), "{e}");
        let e = err(verify(
            &m,
            br#"{"signatures":[]}"#,
            &trust(&[&keys()[0]]),
            "1.2.3",
        ));
        assert!(e.contains("not signed by a key"), "{e}");
        let e = err(verify(&m, &s, &TrustedKeys::default(), "1.2.3"));
        assert!(e.contains("trusts no release signing key"), "{e}");
    }

    /// An old release's own files, served under a newer tag.
    #[test]
    fn a_replayed_older_manifest_is_refused() {
        let (m, s) = signed();
        let e = err(verify(m, s, &trust(&[&keys()[0]]), "1.3.0"));
        assert!(e.contains("is for 1.2.3, not 1.3.0"), "{e}");
    }

    /// Rules that hold even for a signed manifest. `check` runs after the
    /// signatures, so it is exercised directly rather than by signing each case.
    #[test]
    fn a_malformed_manifest_is_refused() {
        let good = manifest("1.2.3");
        good.check("1.2.3").unwrap();
        let mut newer_schema = good.clone();
        newer_schema.schema = 2;
        let mut path = good.clone();
        path.artifacts[0].name = "../../dira".into();
        let mut digest = good.clone();
        digest.artifacts[0].sha256 = "zz".repeat(32);
        let mut twice = good.clone();
        twice.artifacts.push(twice.artifacts[0].clone());
        for bad in [newer_schema, path, digest, twice] {
            assert!(bad.check("1.2.3").is_err(), "{bad:?}");
        }
        assert!(manifest("not/semver").check("not/semver").is_err());
    }

    /// The names a 0.x updater builds must not exist on a 1.x release.
    #[test]
    fn a_0_x_updater_finds_no_archive() {
        for t in TARGETS {
            let old = format!("dira-1.0.0-{t}");
            assert!(!archive_name("1.0.0", t).starts_with(&old));
        }
    }
}
