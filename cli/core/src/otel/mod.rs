//! OpenTelemetry from the harness: decode, reduce, compare, re-encode.
//!
//! Everything here is pure. The daemon owns the sockets and the store
//! (`dirad::otel`). A record is reduced by an allowlist while it is being
//! decoded, so a value dira does not keep never leaves the decoder (DIRASH-0090).

pub mod compare;
pub mod config;
pub mod decode;
pub mod encode;
pub mod pb;
pub mod reduce;

use serde::{Deserialize, Serialize};

/// An OTLP signal, one path each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Signal {
    Logs,
    Metrics,
    Traces,
}

impl Signal {
    pub const ALL: [Signal; 3] = [Signal::Logs, Signal::Metrics, Signal::Traces];

    pub fn as_str(self) -> &'static str {
        match self {
            Signal::Logs => "logs",
            Signal::Metrics => "metrics",
            Signal::Traces => "traces",
        }
    }

    /// The OTLP/HTTP request path.
    pub fn path(self) -> &'static str {
        match self {
            Signal::Logs => "/v1/logs",
            Signal::Metrics => "/v1/metrics",
            Signal::Traces => "/v1/traces",
        }
    }
}
