//! How a device gets its identity: claim with a code or a runner token, or log
//! in through the browser (DIRASH-0078).
//!
//! In both, the cloud assigns the `deviceId` and the device proves it holds the
//! key it registers. The key is checked before any code is spent.
//!
//! ## Browser login
//! It follows RFC 8628 (Device Authorization Grant), with JSON bodies and the
//! outcome in a `status` field instead of an OAuth error code.
//!
//! ```text
//! start   device -> cloud   its public key and a label
//!         cloud  -> device  deviceCode (secret), userCode, verificationUri,
//!                           expiresIn, interval
//! person  opens verificationUri, signs in, compares userCode (and may compare
//!         the key fingerprint), approves or denies
//! poll    device -> cloud   deviceCode, at most every `interval` seconds
//!         cloud  -> device  pending | slow_down | denied | expired | approved
//!                           (approved carries a single-use challenge)
//! finish  device -> cloud   deviceCode and challenge, signed by the key from start
//!         cloud  -> device  DeviceBinding
//! ```
//!
//! - `deviceCode` has at least 256 bits of entropy. The cloud stores a hash.
//! - `userCode` is 8 characters from `BCDFGHJKLMNPQRSTVWXZ`, shown as
//!   `WDJB-MJHT`. The cloud compares it without case, spaces or dashes and
//!   limits attempts (RFC 8628 sections 5.1 and 6.1).
//! - A login lives at most 15 minutes. `expired` and `denied` are final.
//! - `slow_down` adds 5 seconds to the interval, for this and every later poll.
//!   So does a poll that times out (RFC 8628 section 3.5).
//! - A login finishes once. The same signed finish sent again (a lost answer)
//!   returns the same [`DeviceBinding`]; any other finish is refused with
//!   `code_used`.
//! - A key that already belongs to a device is refused with `key_in_use`,
//!   unless it is the same claim or login repeated.

use crate::signing::DevicePublicKey;
use crate::ClientInfo;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What authorizes a claim. Exactly one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ClaimCredential {
    /// A short-lived, single-use code a signed-in person got from the web app.
    LinkCode { value: String },
    /// A revocable token for machines with nobody at the keyboard. It can be
    /// used many times; each claim makes a new device.
    RunnerToken { value: String },
}

/// Bind this device to an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClaimRequest {
    pub credential: ClaimCredential,
    pub public_key: DevicePublicKey,
    /// Makes a repeated claim return the same device. The cloud keys it with
    /// the credential. It is not an identity.
    pub client_nonce: String,
    /// RFC 3339. The cloud refuses a claim more than 5 minutes off its own
    /// clock with `stale_request`.
    pub sent_at: String,
    /// The name the person sees for this device, usually its hostname.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientInfo>,
}

/// `POST /api/device/v1/claim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClaimEnvelope {
    pub schema_version: String,
    pub payload: ClaimRequest,
    /// By `payload.publicKey`, context `dira/v1/claim`.
    pub sig: String,
}

/// The identity the cloud gave this device: the answer to a claim and to a
/// finished login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceBinding {
    /// Chosen by the cloud. Opaque: compare it, never parse it.
    pub device_id: String,
    /// The generation this device now belongs to (see
    /// [`crate::ServerMeta::generation`]).
    pub generation: String,
}

/// `POST /api/device/v1/login/start`. Unsigned: the device proves its key at
/// the end, and nothing is granted here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginStartRequest {
    pub schema_version: String,
    /// The key the login is for. Only this key can finish it.
    pub public_key: DevicePublicKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientInfo>,
}

/// The answer to a login start (RFC 8628 section 3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginStartResponse {
    /// Secret. Never shown, logged or put in a URL.
    pub device_code: String,
    /// What the person compares or types, `WDJB-MJHT`.
    pub user_code: String,
    /// The page to open. The device opens it only when its origin is the
    /// configured cloud's.
    pub verification_uri: String,
    /// The same page with the user code filled in. The page still asks the
    /// person to compare the code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_uri_complete: Option<String>,
    /// Seconds until both codes expire. At most 900.
    pub expires_in: u32,
    /// Fewest seconds between two polls.
    pub interval: u32,
}

/// `POST /api/device/v1/login/poll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginPollRequest {
    pub schema_version: String,
    pub device_code: String,
}

/// The state of a login. Always a 200; an unknown `deviceCode` reads `expired`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LoginPollResponse {
    /// Nobody has decided yet. Poll again after the interval.
    Pending,
    /// As pending, and the interval grows by 5 seconds from now on.
    SlowDown,
    /// The person refused. Final.
    Denied,
    /// The codes are too old. Final; start again.
    Expired,
    /// The person approved. Finish before the codes expire.
    Approved {
        /// A random value for this login, at least 128 bits. The finish signs
        /// it, so an old signature cannot finish a new login. Polling again
        /// returns the same one.
        challenge: String,
    },
}

/// Collect the approved identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginFinishRequest {
    pub device_code: String,
    pub challenge: String,
    /// The key from the start. The cloud refuses any other.
    pub public_key: DevicePublicKey,
}

/// `POST /api/device/v1/login/finish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginFinishEnvelope {
    pub schema_version: String,
    pub payload: LoginFinishRequest,
    /// By the key from the start, context `dira/v1/login-finish`.
    pub sig: String,
}

/// Emit-only root for the requests that give a device its identity. Never
/// constructed (see [`crate::ContractResponses`]).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuthRequests {
    pub claim: ClaimEnvelope,
    pub login_start: LoginStartRequest,
    pub login_poll: LoginPollRequest,
    pub login_finish: LoginFinishEnvelope,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_poll_answers_with_one_of_five_states() {
        for (body, want) in [
            (json!({"status": "pending"}), LoginPollResponse::Pending),
            (json!({"status": "slow_down"}), LoginPollResponse::SlowDown),
            (json!({"status": "denied"}), LoginPollResponse::Denied),
            (json!({"status": "expired"}), LoginPollResponse::Expired),
            (
                json!({"status": "approved", "challenge": "c"}),
                LoginPollResponse::Approved {
                    challenge: "c".into(),
                },
            ),
        ] {
            assert_eq!(serde_json::to_value(&want).unwrap(), body);
            assert_eq!(
                serde_json::from_value::<LoginPollResponse>(body).unwrap(),
                want
            );
        }
        // An approval without its challenge cannot be finished: not an approval.
        for bad in [
            json!({"status": "approved"}),
            json!({"status": "ok"}),
            json!({}),
        ] {
            assert!(serde_json::from_value::<LoginPollResponse>(bad).is_err());
        }
    }

    #[test]
    fn a_claim_names_exactly_one_credential() {
        let c = ClaimCredential::RunnerToken { value: "rt".into() };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({"kind": "runner_token", "value": "rt"})
        );
        assert!(serde_json::from_value::<ClaimCredential>(json!({"value": "x"})).is_err());
    }

    #[test]
    fn a_binding_without_a_generation_is_refused() {
        assert!(serde_json::from_value::<DeviceBinding>(json!({"deviceId": "d"})).is_err());
    }
}
