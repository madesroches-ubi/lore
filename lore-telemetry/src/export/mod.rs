// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! OTLP export from a client process, on the net runtime.

mod builders;
mod http_client;

pub use builders::log_exporter;
pub use builders::metric_exporter;
pub use builders::span_exporter;
pub use http_client::NetHttpClient;

/// The path an OTLP/HTTP logs request is posted to.
pub const LOGS_PATH: &str = "/v1/logs";
/// The path an OTLP/HTTP metrics request is posted to.
pub const METRICS_PATH: &str = "/v1/metrics";
/// The path an OTLP/HTTP traces request is posted to.
pub const TRACES_PATH: &str = "/v1/traces";

/// The URL an OTLP/HTTP exporter posts a signal to: the base `endpoint` and `signal_path`.
///
/// The SDK adds no path to an endpoint set in code. A path prefix on the base is kept.
pub fn signal_endpoint(endpoint: &str, signal_path: &str) -> String {
    format!("{}{signal_path}", endpoint.trim_end_matches('/'))
}
