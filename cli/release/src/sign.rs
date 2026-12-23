//! Making release keys, manifests and signatures. Used by the `dira-release`
//! tool and by tests; `dira` itself only verifies.

use crate::*;
use ed25519_dalek::Signer as _;
use getrandom::{rand_core::UnwrapErr, SysRng};
use std::path::Path;

/// Both secret halves of one signing key.
pub struct SecretKey {
    ed25519: ed25519_dalek::SigningKey,
    slh_dsa: slh_dsa::SigningKey<SlhParams>,
}

impl SecretKey {
    pub fn generate() -> Self {
        let mut rng = UnwrapErr(SysRng);
        Self {
            ed25519: ed25519_dalek::SigningKey::generate(&mut rng),
            slh_dsa: slh_dsa::SigningKey::new(&mut rng),
        }
    }

    /// From the two base64 secrets [`Self::to_base64`] produced. The errors never
    /// carry the input: it is a secret, and this runs in CI logs.
    pub fn from_base64(ed25519: &str, slh_dsa: &str) -> Result<Self> {
        let decode = |name: &str, v: &str| {
            B64.decode(v.trim())
                .map_err(|_| anyhow::anyhow!("the {name} signing key is not valid base64"))
        };
        let ed: [u8; 32] = decode("Ed25519", ed25519)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("the Ed25519 signing key is not 32 bytes"))?;
        let slh = slh_dsa::SigningKey::try_from(&decode("SLH-DSA", slh_dsa)?[..])
            .map_err(|_| anyhow::anyhow!("the SLH-DSA signing key is malformed"))?;
        Ok(Self {
            ed25519: ed25519_dalek::SigningKey::from_bytes(&ed),
            slh_dsa: slh,
        })
    }

    /// `(ed25519, slh_dsa)`.
    pub fn to_base64(&self) -> (String, String) {
        (
            B64.encode(self.ed25519.to_bytes()),
            B64.encode(self.slh_dsa.to_bytes()),
        )
    }

    pub fn public(&self) -> PublicKey {
        let slh: &slh_dsa::VerifyingKey<SlhParams> = self.slh_dsa.as_ref();
        PublicKey {
            ed25519: B64.encode(self.ed25519.verifying_key().to_bytes()),
            slh_dsa: B64.encode(slh.to_bytes()),
        }
    }
}

/// The contents of [`SIGNATURES_NAME`]: one entry per key.
pub fn sign_manifest(manifest: &[u8], keys: &[&SecretKey]) -> Vec<u8> {
    let message = message(manifest);
    let signatures = keys
        .iter()
        .map(|k| Signature {
            key: k.public().id(),
            ed25519: B64.encode(k.ed25519.sign(&message).to_bytes()),
            slh_dsa: B64.encode(k.slh_dsa.sign(&message).to_bytes()),
        })
        .collect();
    let mut out = serde_json::to_vec_pretty(&SignatureFile { signatures })
        .expect("a signature file always serializes");
    out.push(b'\n');
    out
}

/// Hash the archives in `dir` into a manifest for `version`. Fails if any of
/// `targets` is missing or empty: an incomplete release must never be signed.
///
/// One artifact per line, in a fixed field order: install.sh reads this file with
/// `sed`, because it cannot assume `jq`.
pub fn build_manifest(dir: &Path, version: &str, targets: &[&str]) -> Result<Vec<u8>> {
    let mut artifacts = Vec::new();
    for target in targets {
        let name = archive_name(version, target);
        let bytes = std::fs::read(dir.join(&name))
            .with_context(|| format!("release {version} is incomplete: {name}"))?;
        if bytes.is_empty() {
            bail!("release {version} is incomplete: {name} is empty");
        }
        artifacts.push(Artifact {
            target: target.to_string(),
            name,
            sha256: hex::encode(Sha256::digest(&bytes)),
        });
    }
    let manifest = Manifest {
        schema: SCHEMA,
        version: version.to_string(),
        artifacts,
    };
    manifest.check(version)?;

    let lines: Vec<String> = manifest
        .artifacts
        .iter()
        .map(|a| Ok(format!("    {}", serde_json::to_string(a)?)))
        .collect::<Result<_>>()?;
    Ok(format!(
        "{{\n  \"schema\": {SCHEMA},\n  \"version\": {},\n  \"artifacts\": [\n{}\n  ]\n}}\n",
        serde_json::to_string(&manifest.version)?,
        lines.join(",\n")
    )
    .into_bytes())
}

/// Build, sign and write both files into `dir`, then check them the way a client
/// will. Fails, leaving nothing behind, unless a client that trusts `trusted`
/// would accept the result: signing with a key no released dira pins would
/// strand every install.
pub fn sign_release(
    dir: &Path,
    version: &str,
    targets: &[&str],
    keys: &[&SecretKey],
    trusted: &TrustedKeys,
) -> Result<()> {
    // During a rotation the next key is configured before older tags know it.
    // Rebuilding one of those must still work, with the key it does pin.
    let usable: Vec<&SecretKey> = keys
        .iter()
        .copied()
        .filter(|k| trusted.contains(&k.public()))
        .collect();
    if usable.is_empty() {
        bail!("no signing key given is in cli/release/keys/trusted.json at this tag");
    }
    let manifest = build_manifest(dir, version, targets)?;
    let signatures = sign_manifest(&manifest, &usable);
    verify(&manifest, &signatures, trusted, version).context("self-check")?;
    std::fs::write(dir.join(SIGNATURES_NAME), signatures)?;
    std::fs::write(dir.join(MANIFEST_NAME), manifest)?;
    Ok(())
}

/// Check the files in `dir` as a client would, and every archive they list.
pub fn verify_release(dir: &Path, version: &str, trusted: &TrustedKeys) -> Result<Manifest> {
    let read = |name: &str| std::fs::read(dir.join(name)).with_context(|| format!("read {name}"));
    let manifest = verify(
        &read(MANIFEST_NAME)?,
        &read(SIGNATURES_NAME)?,
        trusted,
        version,
    )?;
    for a in manifest.artifacts() {
        if hex::encode(Sha256::digest(read(&a.name)?)) != a.sha256 {
            bail!("{} does not match the manifest", a.name);
        }
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: [&str; 2] = ["x86_64-unknown-linux-musl", "x86_64-pc-windows-msvc"];

    fn release(version: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for t in T {
            std::fs::write(dir.path().join(archive_name(version, t)), t).unwrap();
        }
        dir
    }

    fn trusting(key: &SecretKey) -> TrustedKeys {
        TrustedKeys(vec![key.public()])
    }

    #[test]
    fn a_complete_release_signs_and_verifies_and_a_swapped_archive_does_not() {
        let dir = release("1.0.0");
        let key = SecretKey::generate();
        // The key survives the trip through CI secrets.
        let (ed, slh) = key.to_base64();
        let key = SecretKey::from_base64(&format!("{ed}\n"), &slh).unwrap();
        sign_release(dir.path(), "1.0.0", &T, &[&key], &trusting(&key)).unwrap();
        verify_release(dir.path(), "1.0.0", &trusting(&key)).unwrap();

        std::fs::write(dir.path().join(archive_name("1.0.0", T[0])), "evil").unwrap();
        assert!(verify_release(dir.path(), "1.0.0", &trusting(&key)).is_err());
    }

    #[test]
    fn a_half_uploaded_release_is_never_signed() {
        let dir = release("1.0.0");
        let missing = archive_name("1.0.0", T[1]);
        std::fs::remove_file(dir.path().join(&missing)).unwrap();
        let e = build_manifest(dir.path(), "1.0.0", &T).unwrap_err();
        assert!(format!("{e:#}").contains(&missing), "{e:#}");
        std::fs::write(dir.path().join(&missing), "").unwrap();
        assert!(build_manifest(dir.path(), "1.0.0", &T).is_err());
    }

    #[test]
    fn a_key_no_client_pins_cannot_sign() {
        let dir = release("1.0.0");
        let key = SecretKey::generate();
        let e = sign_release(dir.path(), "1.0.0", &T, &[&key], &TrustedKeys::default());
        assert!(e.unwrap_err().to_string().contains("trusted.json"));
        assert!(!dir.path().join(MANIFEST_NAME).exists());

        // One pinned key is enough, whatever else is configured.
        let next = SecretKey::generate();
        sign_release(dir.path(), "1.0.0", &T, &[&next, &key], &trusting(&key)).unwrap();
        verify_release(dir.path(), "1.0.0", &trusting(&key)).unwrap();
    }

    #[test]
    fn a_bad_secret_is_never_echoed() {
        for (ed, slh) in [("s3cret!", ""), ("c2VjcmV0", "c2VjcmV0")] {
            let e = format!("{:#}", SecretKey::from_base64(ed, slh).err().unwrap());
            assert!(!e.contains(ed), "{e}");
        }
    }

    /// The shape install.sh parses with `sed`.
    #[test]
    fn the_manifest_keeps_one_artifact_per_line() {
        let dir = release("1.0.0");
        let text = String::from_utf8(build_manifest(dir.path(), "1.0.0", &T).unwrap()).unwrap();
        for t in T {
            let line = text.lines().find(|l| l.contains(t)).unwrap();
            assert!(line.contains(&format!(r#""name":"{}""#, archive_name("1.0.0", t))));
            assert!(line.contains(r#""sha256":""#));
        }
    }
}
