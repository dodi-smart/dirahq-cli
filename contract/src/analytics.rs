//! Anonymous product analytics: which commands are used, how long they take and
//! how often they fail (DIRASH-0097).
//!
//! `POST /api/device/v1/analytics` with an [`AnalyticsRequest`], answered with an
//! [`AnalyticsAck`]. It shares the prefix of the device routes and nothing else
//! with them. The request is unsigned and names no device, account, workspace or
//! repo.
//!
//! ## What the sender does
//! - It sends nothing until the person was told, and nothing at all while any
//!   opt-out applies.
//! - It sends a request on a connection of its own, with no cookie, and with no
//!   header that names the machine.
//! - It sends an event at most a few times, then drops it. Only 429, 5xx, no
//!   answer, and a 2xx without an [`AnalyticsAck`] are tried again. Any other
//!   answer drops the events, 404 included.
//!
//! ## What the receiver does
//! - It never answers with a cookie, never asks for a login, and never reads one.
//! - It never stores the sender's address, and never joins `installId` to a
//!   device, an account or a signed request, by time or by address either.
//! - It refuses a body over [`MAX_BODY_BYTES`] with 413, more than
//!   [`MAX_EVENTS`] events or a malformed request with 400, and too many
//!   requests with 429.
//! - It checks each event on its own. An event it does not know comes from a
//!   newer dira: it is skipped, and the others count.
//! - It counts an event once per (`installId`, `id`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The most events in one request.
pub const MAX_EVENTS: usize = 100;
/// The largest request body, in bytes.
pub const MAX_BODY_BYTES: usize = 32 * 1024;
/// Durations above an hour are sent as an hour.
pub const MAX_DURATION_MS: u32 = 3_600_000;

/// `POST /api/device/v1/analytics`. Unsigned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnalyticsRequest {
    /// Semver of this contract.
    pub schema_version: String,
    /// A random UUID (version 4), made for this and used for nothing else. It
    /// is not derived from the machine, the device key or the account. Turning
    /// analytics off deletes it, and turning them on makes a new one.
    #[schemars(regex(
        pattern = r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
    ))]
    pub install_id: String,
    pub client: AnalyticsClient,
    /// Oldest first.
    #[schemars(length(min = 1, max = 100))]
    pub events: Vec<AnalyticsEvent>,
}

/// The dira that sends the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnalyticsClient {
    /// The version of dira, e.g. `1.0.0`.
    #[schemars(length(min = 1, max = 32))]
    pub version: String,
    pub os: AnalyticsOs,
    pub arch: AnalyticsArch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsOs {
    Macos,
    Linux,
    Windows,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum AnalyticsArch {
    #[serde(rename = "aarch64")]
    Aarch64,
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "other")]
    Other,
}

/// One thing that happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnalyticsEvent {
    /// Counts up within one `installId`, with gaps. An event sent twice has the
    /// same one.
    #[schemars(range(min = 1))]
    pub id: u32,
    /// The UTC day, `YYYY-MM-DD`. Never a time.
    #[schemars(regex(pattern = r"^\d{4}-\d{2}-\d{2}$"))]
    pub day: String,
    pub event: AnalyticsKind,
}

/// What happened, by `name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "name",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AnalyticsKind {
    /// A person ran a command in a terminal, and it ended.
    Command {
        command: AnalyticsCommand,
        outcome: AnalyticsOutcome,
        /// Whole milliseconds, at most [`MAX_DURATION_MS`].
        #[schemars(range(max = 3_600_000))]
        duration_ms: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsOutcome {
    Ok,
    /// The command failed. What the error said is never sent.
    Failed,
}

/// The command, from this list. Never its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnalyticsCommand {
    CloudInit,
    CloudRefresh,
    Config,
    Daemon,
    DeviceLink,
    DeviceResync,
    DeviceRotateKey,
    DeviceStatus,
    DeviceUnlink,
    Doctor,
    Init,
    Log,
    Login,
    LoopLint,
    Meetings,
    Nuke,
    Onboard,
    Otel,
    RepoAdd,
    Report,
    Sessions,
    Skill,
    Start,
    Status,
    Stop,
    Update,
    Version,
    Watch,
    Zavet,
}

/// The answer to an [`AnalyticsRequest`], on a 200.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsAck {
    /// How many events the receiver read, counting the ones it skipped and the
    /// ones it already had.
    pub received: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> AnalyticsRequest {
        AnalyticsRequest {
            schema_version: crate::SCHEMA_VERSION.into(),
            install_id: "3f0c2b1e-9d47-4c55-8a3e-5b7f1d2c6e90".into(),
            client: AnalyticsClient {
                version: "1.0.0".into(),
                os: AnalyticsOs::Macos,
                arch: AnalyticsArch::Aarch64,
            },
            events: vec![AnalyticsEvent {
                id: 7,
                day: "2026-12-24".into(),
                event: AnalyticsKind::Command {
                    command: AnalyticsCommand::DeviceLink,
                    outcome: AnalyticsOutcome::Ok,
                    duration_ms: 412,
                },
            }],
        }
    }

    /// The whole request, spelled out: a new field has to be added here.
    #[test]
    fn an_analytics_request_is_exactly_this() {
        let body = json!({
            "schemaVersion": "1.0.0",
            "installId": "3f0c2b1e-9d47-4c55-8a3e-5b7f1d2c6e90",
            "client": {"version": "1.0.0", "os": "macos", "arch": "aarch64"},
            "events": [{
                "id": 7,
                "day": "2026-12-24",
                "event": {
                    "name": "command",
                    "command": "device_link",
                    "outcome": "ok",
                    "durationMs": 412,
                },
            }],
        });
        assert_eq!(serde_json::to_value(request()).unwrap(), body);
        assert_eq!(
            serde_json::from_value::<AnalyticsRequest>(body).unwrap(),
            request()
        );
    }

    /// Nothing can be smuggled in beside the known fields, at any level.
    #[test]
    fn an_analytics_request_with_an_extra_field_is_refused() {
        for path in ["", "/client", "/events/0", "/events/0/event"] {
            let mut v = serde_json::to_value(request()).unwrap();
            v.pointer_mut(path)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("repo".into(), json!("github.com/acme/api"));
            assert!(
                serde_json::from_value::<AnalyticsRequest>(v).is_err(),
                "an extra field at {path:?} was taken"
            );
        }
    }

    /// The limits in the schema are the constants the sender uses.
    #[test]
    fn the_analytics_schema_states_the_limits() {
        let s = serde_json::to_string(&schemars::schema_for!(AnalyticsRequest)).unwrap();
        assert!(s.contains(&format!("\"maxItems\":{MAX_EVENTS}")), "{s}");
        assert!(s.contains(&format!("\"maximum\":{MAX_DURATION_MS}")), "{s}");
    }

    /// A full request fits the size limit.
    #[test]
    fn a_full_analytics_request_fits_the_size_limit() {
        let mut r = request();
        r.client.version = "9".repeat(32);
        r.events = (0..MAX_EVENTS as u32)
            .map(|i| AnalyticsEvent {
                id: u32::MAX - i,
                day: "2026-12-24".into(),
                event: AnalyticsKind::Command {
                    command: AnalyticsCommand::DeviceRotateKey,
                    outcome: AnalyticsOutcome::Failed,
                    duration_ms: MAX_DURATION_MS,
                },
            })
            .collect();
        assert!(serde_json::to_vec(&r).unwrap().len() < MAX_BODY_BYTES);
    }
}
