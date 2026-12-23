//! The `[otel]` section: whether dira receives telemetry, and where it sends it.

use super::Signal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Off by default. `dira otel on` turns it on.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OtelKnobs {
    #[serde(default)]
    pub enabled: bool,
    /// The user's own collectors, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub targets: BTreeMap<String, Target>,
}

/// One collector. A signal without a URL is not sent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Target {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traces: Option<String>,
    /// Send what the harness sent, unchanged, instead of the reduced data.
    #[serde(default)]
    pub original: bool,
    /// Also send dira's own `dira.*` metrics.
    #[serde(default)]
    pub dira_signals: bool,
    /// Name projects in `dira.*` metrics. Otherwise they carry a local hash.
    #[serde(default)]
    pub project_names: bool,
    /// Names of the headers to send. Their values are secrets and live in the
    /// keychain (DIRASH-0092).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<String>,
}

impl Target {
    pub fn url(&self, signal: Signal) -> Option<&str> {
        match signal {
            Signal::Logs => self.logs.as_deref(),
            Signal::Metrics => self.metrics.as_deref(),
            Signal::Traces => self.traces.as_deref(),
        }
    }

    pub fn set_url(&mut self, signal: Signal, url: Option<String>) {
        match signal {
            Signal::Logs => self.logs = url,
            Signal::Metrics => self.metrics = url,
            Signal::Traces => self.traces = url,
        }
    }

    /// Why this target cannot be used, if it cannot.
    pub fn check(&self, own_port: u16) -> Result<(), String> {
        for url in Signal::ALL.iter().filter_map(|s| self.url(*s)) {
            check_url(url, own_port)?;
        }
        Ok(())
    }
}

/// A target's name: it becomes part of a config key and a keychain entry.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    ok.then_some(())
        .ok_or_else(|| "a target name is 1 to 32 characters of a-z, 0-9 and `-`".to_string())
}

/// The keychain account that holds a target's header values.
pub fn secret_account(target: &str) -> String {
    format!("otel-target:{target}")
}

/// `meta` prefix of a target's cursors, one per signal.
pub fn cursor_prefix(target: &str) -> String {
    format!("otel_cursor:{target}:")
}

/// Whether a parsed URL points at this machine.
pub fn is_loopback(url: &reqwest::Url) -> bool {
    matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    )
}

/// A plain http(s) URL. One with a password or a query is refused, because the
/// config file and `dira otel status` show it. The message never repeats it.
pub fn check_url(raw: &str, own_port: u16) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw).map_err(|_| "the endpoint is not a URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("the endpoint must start with http:// or https://".into());
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
        return Err(
            "the endpoint has credentials or a query in it. Send secrets as a header instead \
             (`--headers-stdin`), which dira keeps in the keychain"
                .into(),
        );
    }
    if is_loopback(&url) && url.port_or_known_default() == Some(own_port) {
        return Err("the endpoint is dira's own receiver".into());
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_that_would_show_a_secret_or_loop_is_refused() {
        assert!(check_url("https://ingest.example.com/v1/logs", 8723).is_ok());
        assert!(check_url("http://localhost:4318/v1/logs", 8723).is_ok());
        for bad in [
            "https://user:hunter2@example.com/v1/logs",
            "https://example.com/v1/logs?key=hunter2",
            "http://127.0.0.1:8723/v1/logs",
            "http://[::1]:8723/v1/logs",
            "file:///etc/passwd",
            "hunter2",
        ] {
            let e = check_url(bad, 8723).unwrap_err();
            assert!(!e.contains("hunter2"), "{e}");
        }
    }
}
