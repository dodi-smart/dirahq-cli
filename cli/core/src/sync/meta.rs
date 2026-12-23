//! Reading which cloud answers at an address (DIRASH-0079).

use dira_contract::{routes, ServerMeta, SCHEMA_VERSION};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Why there is no meta.
#[derive(Debug)]
pub enum MetaError {
    /// Network, 5xx or 429: ask again later.
    Unreachable {
        message: String,
        retry_after: Option<Duration>,
    },
    /// Something answers there, and it does not speak this contract: a 0.x
    /// cloud, a parked domain, a sign-in page.
    NotACloud(String),
}

impl std::fmt::Display for MetaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable { message, .. } | Self::NotACloud(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for MetaError {}

/// `GET /api/device/v1/meta` at `base` (without a trailing slash).
pub async fn read_meta(client: &reqwest::Client, base: &str) -> Result<ServerMeta, MetaError> {
    let unreachable = |message| MetaError::Unreachable {
        message,
        retry_after: None,
    };
    let resp = client
        .get(format!("{base}{}", routes::META))
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| unreachable(format!("cannot reach {base}: {e}")))?;
    let status = resp.status();
    if status.is_server_error() || status.as_u16() == 429 {
        return Err(MetaError::Unreachable {
            message: format!("{base} answered {status}"),
            retry_after: resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(super::parse_retry_after_secs)
                .map(Duration::from_secs),
        });
    }
    let not_a_cloud = |why: String| {
        MetaError::NotACloud(format!(
            "{base} does not answer as a dira 1.x cloud ({why})"
        ))
    };
    if !status.is_success() {
        return Err(not_a_cloud(status.to_string()));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| unreachable(format!("cannot read from {base}: {e}")))?;
    let meta: ServerMeta = serde_json::from_str(&body).map_err(|e| not_a_cloud(e.to_string()))?;
    if meta.generation.is_empty() {
        return Err(not_a_cloud("no generation".into()));
    }
    Ok(meta)
}

/// Whether the cloud no longer accepts this build's contract. A cloud that is
/// merely older ignores what it does not know, so that never stops a send.
pub fn too_old_for(meta: &ServerMeta) -> bool {
    let core = |v: &str| {
        let mut parts = v.trim().split(['-', '+']).next()?.split('.');
        let mut n = || parts.next().map_or(Some(0u64), |p| p.parse().ok());
        Some((n()?, n()?, n()?))
    };
    match (core(SCHEMA_VERSION), core(&meta.min_schema_version)) {
        (Some(ours), Some(min)) => ours < min,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_cloud_that_dropped_our_version_is_too_new() {
        let meta = |min: &str| ServerMeta {
            generation: "g".into(),
            schema_version: "9.0.0".into(),
            min_schema_version: min.into(),
            accept_encodings: vec![],
        };
        assert!(too_old_for(&meta("1.0.1")));
        assert!(too_old_for(&meta("2.0.0-beta.1")));
        for fine in ["1.0.0", "1", "0.9.0", "", "next"] {
            assert!(!too_old_for(&meta(fine)), "{fine}");
        }
    }
}
