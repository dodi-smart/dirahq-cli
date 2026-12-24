//! How a device signs: one algorithm, one byte layout, one context per purpose
//! (DIRASH-0077).
//!
//! The algorithm is `id-MLDSA65-Ed25519-SHA512` of **RFC 10073** (Composite
//! ML-DSA, OID 1.3.6.1.5.5.7.6.48), called [`ALGORITHM`] on this wire. The
//! message `M` is the RFC 8785 (JCS) encoding of the envelope's `payload`, and
//! `ctx` is [`SigningPurpose::context`]:
//!
//! ```text
//! M'  = PREFIX || LABEL || len(ctx) as one byte || ctx || SHA-512(M)
//! sig = ML-DSA-65.Sign(mldsaKey, M', ctx = LABEL) || Ed25519.Sign(edKey, M')
//!
//! public key = ML-DSA-65 public key (1952) || Ed25519 public key (32) = 1984 bytes
//! signature  = ML-DSA-65 signature (3309)  || Ed25519 signature (64)  = 3373 bytes
//! secret key = ML-DSA-65 seed (32)         || Ed25519 seed (32)       = 64 bytes
//! ```
//!
//! Keys and signatures travel as standard base64 (RFC 4648 section 4) with
//! padding: 2648 characters for a public key, 4500 for a signature.
//!
//! ## Rules for a verifier
//! - Both signatures must verify. One alone is a bad signature.
//! - Any other length of key or signature is a bad signature.
//! - The key and its algorithm come from the device's registration, never from
//!   the message (a claim, a login finish and a new key's own signature are the
//!   exceptions: they prove possession of the key they carry).
//! - The context comes from the route, never from the message.
//! - `payload.deviceId` must equal the envelope's `deviceId`.
//!
//! The device signs with hedged ML-DSA, so two signatures over the same payload
//! differ. The vectors in `testdata/signing-vector.json` are deterministic.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The wire name of the algorithm. A change to any byte of the layout needs a
/// new name.
pub const ALGORITHM: &str = "mldsa65-ed25519";
/// The registered name of the algorithm in RFC 10073.
pub const ALGORITHM_ID: &str = "id-MLDSA65-Ed25519-SHA512";
/// Its object identifier.
pub const ALGORITHM_OID: &str = "1.3.6.1.5.5.7.6.48";
/// Where the algorithm is defined.
pub const ALGORITHM_SPEC: &str = "RFC 10073";
/// The composite prefix of RFC 10073.
pub const PREFIX: &[u8; 32] = b"CompositeAlgorithmSignatures2025";
/// The composite label, also the ML-DSA context.
pub const LABEL: &[u8] = b"COMPSIG-MLDSA65-Ed25519-SHA512";

pub const MLDSA_PUBLIC_KEY_BYTES: usize = 1952;
pub const MLDSA_SIGNATURE_BYTES: usize = 3309;
pub const PUBLIC_KEY_BYTES: usize = MLDSA_PUBLIC_KEY_BYTES + 32;
pub const SIGNATURE_BYTES: usize = MLDSA_SIGNATURE_BYTES + 64;
pub const SECRET_KEY_BYTES: usize = 32 + 32;

/// What a signature is for. Each purpose has its own RFC 10073 `ctx`, so a
/// signature made for one is invalid for every other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningPurpose {
    /// [`crate::Envelope`].
    Batch,
    /// [`crate::KnowledgeEnvelope`].
    Knowledge,
    /// [`crate::PresenceEnvelope`].
    Presence,
    /// [`crate::BillingSummaryEnvelope`].
    BillingSummary,
    /// [`crate::RotateKeyEnvelope::sig`], by the key being replaced.
    RotateKey,
    /// [`crate::RotateKeyEnvelope::new_key_sig`], by the new key.
    RotateKeyNew,
    /// [`crate::device::ClaimEnvelope`], by the key being registered.
    Claim,
    /// [`crate::device::LoginFinishEnvelope`], by the key being registered.
    LoginFinish,
}

impl SigningPurpose {
    pub const ALL: [SigningPurpose; 8] = [
        Self::Batch,
        Self::Knowledge,
        Self::Presence,
        Self::BillingSummary,
        Self::RotateKey,
        Self::RotateKeyNew,
        Self::Claim,
        Self::LoginFinish,
    ];

    /// The `ctx` this purpose signs under, as ASCII bytes.
    pub const fn context(self) -> &'static str {
        match self {
            Self::Batch => "dira/v1/batch",
            Self::Knowledge => "dira/v1/knowledge",
            Self::Presence => "dira/v1/presence",
            Self::BillingSummary => "dira/v1/billing-summary",
            Self::RotateKey => "dira/v1/rotate-key",
            Self::RotateKeyNew => "dira/v1/rotate-key-new",
            Self::Claim => "dira/v1/claim",
            Self::LoginFinish => "dira/v1/login-finish",
        }
    }
}

/// The algorithms a device key can have. One today; a verifier refuses any
/// other word.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum SignatureAlgorithm {
    /// ML-DSA-65 with Ed25519: `id-MLDSA65-Ed25519-SHA512`, RFC 10073
    /// (October 2026).
    #[default]
    #[serde(rename = "mldsa65-ed25519")]
    Mldsa65Ed25519,
}

/// A device's public key as it is registered.
///
/// People compare keys by fingerprint: the lowercase hex SHA-256 of the 1984
/// raw key bytes. Screens show its first 16 digits as two groups of 8
/// (`215ffcf5 6e97ae1c`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DevicePublicKey {
    pub alg: SignatureAlgorithm,
    /// The 1984 key bytes, standard base64 with padding.
    #[schemars(length(equal = 2648))]
    pub key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_purpose_has_its_own_context() {
        let all: std::collections::BTreeSet<_> =
            SigningPurpose::ALL.iter().map(|p| p.context()).collect();
        assert_eq!(all.len(), SigningPurpose::ALL.len());
        assert!(all.iter().all(|c| c.is_ascii() && c.len() <= 255));
    }

    #[test]
    fn the_algorithm_has_one_wire_name() {
        let json = serde_json::to_string(&SignatureAlgorithm::Mldsa65Ed25519).unwrap();
        assert_eq!(json, format!("\"{ALGORITHM}\""));
        for other in ["\"ed25519\"", "\"ml-dsa-65\"", "\"\""] {
            assert!(serde_json::from_str::<SignatureAlgorithm>(other).is_err());
        }
    }
}
