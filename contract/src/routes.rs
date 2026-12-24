//! Every route a device calls (DIRASH-0076). They share one prefix, so a cloud
//! that does not speak this contract answers 404 to all of them.
//!
//! ## What a status means to the device
//!
//! | Answer | Device |
//! |---|---|
//! | 2xx with the typed body | done |
//! | 2xx with anything else | not an answer from this cloud: nothing is acknowledged, retry later |
//! | 401 `unknown_device` | stop until the person links again |
//! | 403 `runner_revoked` | stop until it is linked again |
//! | 401 `bad_signature` | try a pending or reloaded key once, then stop |
//! | 404, 410 | the cloud is not there: pause everything, keep everything |
//! | 409 `wrong_generation` | another cloud: pause everything, keep everything |
//! | 400 `unsupported_schema_version` | pause until one side is updated |
//! | 413, or 400/422 with a typed `error` | about this batch: after 5 in a row, and only when `meta` still shows the same generation, the device sets the batch aside |
//! | any 2xx with `recordsMissing` above 0 | send it again, 5 times in all, then move on and keep the gap ([`crate::SyncAck::records_missing`]) |
//! | 429 | wait for `Retry-After` |
//! | anything else | retry later |

/// `GET`, unsigned: [`crate::ServerMeta`].
pub const META: &str = "/api/device/v1/meta";
/// `POST` [`crate::Envelope`], answers [`crate::SyncAck`].
pub const INGEST: &str = "/api/device/v1/ingest";
/// `POST` [`crate::KnowledgeEnvelope`], answers [`crate::SyncAck`].
pub const KNOWLEDGE: &str = "/api/device/v1/knowledge";
/// `POST` [`crate::PresenceEnvelope`], answers [`crate::PresenceAck`].
pub const PRESENCE: &str = "/api/device/v1/presence";
/// `POST` [`crate::BillingSummaryEnvelope`]. The answer carries money and is
/// not part of this contract.
pub const BILLING_SUMMARY: &str = "/api/device/v1/billing/summary";
/// `POST` [`crate::RotateKeyEnvelope`], answers [`crate::RotateKeyAck`].
pub const ROTATE_KEY: &str = "/api/device/v1/rotate-key";
/// `POST` [`crate::device::ClaimEnvelope`], answers [`crate::device::DeviceBinding`].
pub const CLAIM: &str = "/api/device/v1/claim";
/// `POST` [`crate::device::LoginStartRequest`], answers [`crate::device::LoginStartResponse`].
pub const LOGIN_START: &str = "/api/device/v1/login/start";
/// `POST` [`crate::device::LoginPollRequest`], answers [`crate::device::LoginPollResponse`].
pub const LOGIN_POLL: &str = "/api/device/v1/login/poll";
/// `POST` [`crate::device::LoginFinishEnvelope`], answers [`crate::device::DeviceBinding`].
pub const LOGIN_FINISH: &str = "/api/device/v1/login/finish";

/// `POST` [`crate::analytics::AnalyticsRequest`], answers
/// [`crate::analytics::AnalyticsAck`]. Anonymous: the table above is not about
/// this one, see [`crate::analytics`].
pub const ANALYTICS: &str = "/api/device/v1/analytics";

/// Every route, for a mock or a router test.
pub const ALL: [&str; 11] = [
    META,
    INGEST,
    KNOWLEDGE,
    PRESENCE,
    BILLING_SUMMARY,
    ROTATE_KEY,
    CLAIM,
    LOGIN_START,
    LOGIN_POLL,
    LOGIN_FINISH,
    ANALYTICS,
];

#[cfg(test)]
mod tests {
    #[test]
    fn all_device_traffic_shares_one_prefix() {
        for r in super::ALL {
            assert!(r.starts_with("/api/device/v1/"), "{r}");
        }
    }
}
