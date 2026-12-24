//! Device keys and signatures.
//!
//! A device key is a composite of ML-DSA-65 and Ed25519, exactly
//! `id-MLDSA65-Ed25519-SHA512` of RFC 10073. [`dira_contract::signing`] has the
//! byte layout and the rules; this module is the implementation, and the only
//! place that touches either component (DIRASH-0077).
//!
//! Payloads are signed over their **canonical JSON (RFC 8785 / JCS)** encoding,
//! so any language can check the same bytes, and under the context of what the
//! signature is for ([`SigningPurpose`]). The secret lives in the OS keychain;
//! only the public key and a `deviceId` ever leave the machine.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
pub use dira_contract::signing::SigningPurpose;
use dira_contract::signing::{
    DevicePublicKey, SignatureAlgorithm, LABEL, MLDSA_PUBLIC_KEY_BYTES, MLDSA_SIGNATURE_BYTES,
    PREFIX, PUBLIC_KEY_BYTES, SECRET_KEY_BYTES, SIGNATURE_BYTES,
};
use ed25519_dalek::Signer;
use ml_dsa::signature::Keypair;
use ml_dsa::MlDsa65;
use serde::Serialize;
use sha2::{Digest, Sha256, Sha512};
use std::sync::Arc;

use crate::Error;

/// A device signing keypair. Cheap to clone: the expanded ML-DSA key is shared.
#[derive(Clone)]
pub struct DeviceKey {
    inner: Arc<Inner>,
}

struct Inner {
    mldsa: ml_dsa::SigningKey<MlDsa65>,
    ed25519: ed25519_dalek::SigningKey,
}

/// Never prints the secret.
impl std::fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DeviceKey({})", self.fingerprint())
    }
}

impl DeviceKey {
    /// Generate a fresh keypair from the OS CSPRNG. Both halves are new: RFC
    /// 10073 forbids reusing a component key anywhere else.
    pub fn generate() -> Self {
        let mut secret = [0u8; SECRET_KEY_BYTES];
        // There is no safe fallback when the OS has no entropy.
        getrandom::fill(&mut secret).expect("the OS entropy source failed");
        Self::from_secret_bytes(&secret)
    }

    /// Reconstruct from the 64 secret bytes: ML-DSA seed, then Ed25519 seed.
    pub fn from_secret_bytes(bytes: &[u8; SECRET_KEY_BYTES]) -> Self {
        let (mldsa, ed) = bytes.split_at(32);
        let mldsa: [u8; 32] = mldsa.try_into().expect("split at 32");
        let ed: [u8; 32] = ed.try_into().expect("64 - 32");
        Self {
            inner: Arc::new(Inner {
                mldsa: ml_dsa::SigningKey::from_seed(&mldsa.into()),
                ed25519: ed25519_dalek::SigningKey::from_bytes(&ed),
            }),
        }
    }

    /// The 64 secret bytes (for the keychain, never synced).
    pub fn secret_bytes(&self) -> [u8; SECRET_KEY_BYTES] {
        let mut out = [0u8; SECRET_KEY_BYTES];
        out[..32].copy_from_slice(self.inner.mldsa.as_seed().as_slice());
        out[32..].copy_from_slice(&self.inner.ed25519.to_bytes());
        out
    }

    /// Standard-base64 secret, for keychain storage.
    pub fn secret_base64(&self) -> String {
        B64.encode(self.secret_bytes())
    }

    /// Restore from a base64 secret.
    pub fn from_secret_base64(s: &str) -> Result<Self, Error> {
        let bytes = B64
            .decode(s.trim())
            .map_err(|e| Error::Crypto(format!("bad secret base64: {e}")))?;
        let arr: [u8; SECRET_KEY_BYTES] = bytes.try_into().map_err(|b: Vec<u8>| {
            Error::Crypto(format!(
                "a device secret is {SECRET_KEY_BYTES} bytes, this one is {}",
                b.len()
            ))
        })?;
        Ok(Self::from_secret_bytes(&arr))
    }

    /// The 1984 public bytes: ML-DSA-65, then Ed25519.
    pub fn public_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PUBLIC_KEY_BYTES);
        out.extend_from_slice(self.inner.mldsa.verifying_key().encode().as_slice());
        out.extend_from_slice(&self.inner.ed25519.verifying_key().to_bytes());
        out
    }

    /// Standard-base64 public key.
    pub fn public_base64(&self) -> String {
        B64.encode(self.public_bytes())
    }

    /// The public key as it is registered with the cloud.
    pub fn public_key(&self) -> DevicePublicKey {
        DevicePublicKey {
            alg: SignatureAlgorithm::Mldsa65Ed25519,
            key: self.public_base64(),
        }
    }

    /// Lowercase hex SHA-256 of [`Self::public_bytes`]: what people compare and
    /// what a rotation is acknowledged with.
    pub fn fingerprint(&self) -> String {
        hex::encode(Sha256::digest(self.public_bytes()))
    }

    /// The part of [`Self::fingerprint`] people compare: its first 16 digits, in
    /// two groups, as the approval page shows them.
    pub fn short_fingerprint(&self) -> String {
        let full = self.fingerprint();
        format!("{} {}", &full[..8], &full[8..16])
    }

    /// Sign a payload over its canonical-JSON encoding; returns a base64
    /// signature valid for `purpose` only.
    pub fn sign_payload<T: Serialize>(
        &self,
        purpose: SigningPurpose,
        payload: &T,
    ) -> Result<String, Error> {
        self.sign_canonical(purpose, &canonical_bytes(payload)?)
    }

    /// Sign bytes that are already the RFC 8785 encoding of a payload (from
    /// [`canonical_bytes`]). Lets a caller that also hashes the payload (the
    /// batch chain) canonicalize once and sign and hash the same bytes.
    pub fn sign_canonical(
        &self,
        purpose: SigningPurpose,
        canonical: &[u8],
    ) -> Result<String, Error> {
        self.sign_raw(canonical, purpose.context().as_bytes(), Hedge::Os)
            .map(|sig| B64.encode(sig))
    }

    /// As [`Self::sign_payload`], with the deterministic variant of ML-DSA. For
    /// the published test vectors only: production signatures are hedged, as
    /// FIPS 204 recommends.
    pub fn sign_payload_deterministic<T: Serialize>(
        &self,
        purpose: SigningPurpose,
        payload: &T,
    ) -> Result<String, Error> {
        let canonical = canonical_bytes(payload)?;
        self.sign_raw(&canonical, purpose.context().as_bytes(), Hedge::None)
            .map(|sig| B64.encode(sig))
    }

    /// `Composite-ML-DSA.Sign(sk, M, ctx)`, RFC 10073.
    fn sign_raw(&self, message: &[u8], ctx: &[u8], hedge: Hedge) -> Result<Vec<u8>, Error> {
        let m = message_representative(message, ctx)?;
        let key = self.inner.mldsa.expanded_key();
        let mldsa = match hedge {
            Hedge::Os => key.sign_randomized(&m, LABEL, &mut getrandom::SysRng),
            Hedge::None => key.sign_deterministic(&m, LABEL),
        }
        .map_err(|_| Error::Crypto("ML-DSA signing failed".into()))?;
        let mut out = Vec::with_capacity(SIGNATURE_BYTES);
        out.extend_from_slice(mldsa.encode().as_slice());
        out.extend_from_slice(&self.inner.ed25519.sign(&m).to_bytes());
        Ok(out)
    }
}

enum Hedge {
    /// Fresh randomness per signature.
    Os,
    /// The same signature every time.
    None,
}

/// `M' = Prefix || Label || len(ctx) || ctx || SHA-512(M)`.
fn message_representative(message: &[u8], ctx: &[u8]) -> Result<Vec<u8>, Error> {
    let len = u8::try_from(ctx.len())
        .map_err(|_| Error::Crypto("a signing context is at most 255 bytes".into()))?;
    let mut m = Vec::with_capacity(PREFIX.len() + LABEL.len() + 1 + ctx.len() + 64);
    m.extend_from_slice(PREFIX);
    m.extend_from_slice(LABEL);
    m.push(len);
    m.extend_from_slice(ctx);
    m.extend_from_slice(&Sha512::digest(message));
    Ok(m)
}

/// `Composite-ML-DSA.Verify(pk, M, s, ctx)`, RFC 10073. True only when the
/// lengths are exact and both component signatures verify.
fn verify_raw(public: &[u8], message: &[u8], sig: &[u8], ctx: &[u8]) -> bool {
    if public.len() != PUBLIC_KEY_BYTES || sig.len() != SIGNATURE_BYTES {
        return false;
    }
    let Ok(m) = message_representative(message, ctx) else {
        return false;
    };
    let (mldsa_pk, ed_pk) = public.split_at(MLDSA_PUBLIC_KEY_BYTES);
    let (mldsa_sig, ed_sig) = sig.split_at(MLDSA_SIGNATURE_BYTES);

    let mldsa_ok = (|| {
        let pk = ml_dsa::VerifyingKey::<MlDsa65>::decode(&mldsa_pk.try_into().ok()?);
        let sig = ml_dsa::Signature::<MlDsa65>::decode(&mldsa_sig.try_into().ok()?)?;
        Some(pk.verify_with_context(&m, LABEL, &sig))
    })()
    .unwrap_or(false);
    // `verify_strict` also refuses small-order keys and malleable signatures.
    let ed_ok = (|| {
        let pk = ed25519_dalek::VerifyingKey::from_bytes(ed_pk.try_into().ok()?).ok()?;
        let sig = ed25519_dalek::Signature::from_bytes(ed_sig.try_into().ok()?);
        Some(pk.verify_strict(&m, &sig).is_ok())
    })()
    .unwrap_or(false);
    mldsa_ok && ed_ok
}

/// The RFC 8785 (JCS) encoding of `payload`: the exact bytes every signature
/// here covers.
pub fn canonical_bytes<T: Serialize>(payload: &T) -> Result<Vec<u8>, Error> {
    serde_jcs::to_vec(payload).map_err(|e| Error::Crypto(format!("canonicalize: {e}")))
}

/// Verify a base64 signature over a payload against a base64 public key, for
/// one purpose. `Err` only when the payload has no canonical form or the inputs
/// are not base64; a wrong length or a missing half is `Ok(false)`.
pub fn verify_payload<T: Serialize>(
    purpose: SigningPurpose,
    public_base64: &str,
    sig_base64: &str,
    payload: &T,
) -> Result<bool, Error> {
    let public = B64
        .decode(public_base64.trim())
        .map_err(|e| Error::Crypto(format!("bad public base64: {e}")))?;
    let sig = B64
        .decode(sig_base64.trim())
        .map_err(|e| Error::Crypto(format!("bad signature base64: {e}")))?;
    let canonical = canonical_bytes(payload)?;
    Ok(verify_raw(
        &public,
        &canonical,
        &sig,
        purpose.context().as_bytes(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const P: SigningPurpose = SigningPurpose::Batch;

    fn d(v: &serde_json::Value, k: &str) -> Vec<u8> {
        B64.decode(v[k].as_str().unwrap()).unwrap()
    }

    /// The working group's own vector for this algorithm.
    #[test]
    fn the_published_rfc_10073_vectors_pass() {
        let v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contract/testdata/rfc10073-mldsa65-ed25519.json"
        ))
        .unwrap();
        let (m, ctx, pk) = (d(&v, "m"), d(&v, "ctx"), d(&v, "pk"));
        let key = DeviceKey::from_secret_bytes(&d(&v, "sk").try_into().unwrap());
        assert_eq!(key.public_bytes(), pk, "the key pair");
        assert!(verify_raw(&pk, &m, &d(&v, "s"), b""));
        assert!(verify_raw(&pk, &m, &d(&v, "sWithContext"), &ctx));
        // The context counts, both ways.
        assert!(!verify_raw(&pk, &m, &d(&v, "s"), &ctx));
        assert!(!verify_raw(&pk, &m, &d(&v, "sWithContext"), b""));
        // And what this code signs is valid under the same key.
        let own = key.sign_raw(&m, &ctx, Hedge::Os).unwrap();
        assert!(verify_raw(&pk, &m, &own, &ctx));
        // Ed25519 is deterministic, so that half must be byte-identical.
        assert_eq!(
            own[MLDSA_SIGNATURE_BYTES..],
            d(&v, "sWithContext")[MLDSA_SIGNATURE_BYTES..]
        );
    }

    #[test]
    fn sign_then_verify_roundtrips_and_a_tampered_payload_fails() {
        let key = DeviceKey::generate();
        let sig = key.sign_payload(P, &json!({ "a": 1, "n": 3 })).unwrap();
        let ok = |p| verify_payload(P, &key.public_base64(), &sig, &p).unwrap();
        assert!(ok(json!({ "n": 3, "a": 1 })), "key order does not matter");
        assert!(!ok(json!({ "a": 1, "n": 4 })));
    }

    #[test]
    fn a_signature_is_valid_for_one_purpose_only() {
        let key = DeviceKey::generate();
        let payload = json!({ "deviceId": "d" });
        for made_for in SigningPurpose::ALL {
            let sig = key.sign_payload(made_for, &payload).unwrap();
            for used_for in SigningPurpose::ALL {
                assert_eq!(
                    verify_payload(used_for, &key.public_base64(), &sig, &payload).unwrap(),
                    made_for == used_for,
                    "{made_for:?} used as {used_for:?}"
                );
            }
        }
    }

    /// Each half alone, or a half from somewhere else, is refused.
    #[test]
    fn both_halves_must_verify() {
        let (key, other) = (DeviceKey::generate(), DeviceKey::generate());
        let ctx = P.context().as_bytes();
        let pk = key.public_bytes();
        let good = key.sign_raw(b"m", ctx, Hedge::Os).unwrap();
        let bad = other.sign_raw(b"m", ctx, Hedge::Os).unwrap();
        assert!(verify_raw(&pk, b"m", &good, ctx));
        let n = MLDSA_SIGNATURE_BYTES;
        for (name, sig) in [
            ("ML-DSA only", good[..n].to_vec()),
            ("Ed25519 only", good[n..].to_vec()),
            ("ML-DSA, zeros", [&good[..n], &[0; 64]].concat()),
            ("zeros, Ed25519", [&vec![0; n][..], &good[n..]].concat()),
            ("foreign ML-DSA", [&bad[..n], &good[n..]].concat()),
            ("foreign Ed25519", [&good[..n], &bad[n..]].concat()),
            ("truncated", good[..good.len() - 1].to_vec()),
            ("one byte more", [&good[..], &[0]].concat()),
            ("empty", vec![]),
        ] {
            assert!(!verify_raw(&pk, b"m", &sig, ctx), "{name}");
        }
        assert!(!verify_raw(&pk[..pk.len() - 1], b"m", &good, ctx));
        assert!(!verify_raw(&other.public_bytes(), b"m", &good, ctx));
    }

    #[test]
    fn production_signatures_are_hedged() {
        let key = DeviceKey::generate();
        let p = json!({});
        assert_ne!(
            key.sign_payload(P, &p).unwrap(),
            key.sign_payload(P, &p).unwrap()
        );
        assert_eq!(
            key.sign_payload_deterministic(P, &p).unwrap(),
            key.sign_payload_deterministic(P, &p).unwrap()
        );
    }

    #[test]
    fn the_secret_roundtrips_and_a_0x_seed_is_refused() {
        let key = DeviceKey::generate();
        let restored = DeviceKey::from_secret_base64(&key.secret_base64()).unwrap();
        assert_eq!(key.public_base64(), restored.public_base64());
        assert_eq!(key.fingerprint().len(), 64);
        assert!(DeviceKey::from_secret_base64(&B64.encode([1u8; 32])).is_err());
        assert!(!format!("{key:?}").contains(&key.secret_base64()));
    }
}
