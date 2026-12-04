// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The configuration of a client process's telemetry: the `[telemetry]` table of the user-level
//! `config.toml`, or the same table passed to the C API.

use std::collections::BTreeMap;
use std::time::Duration;

use lore_base::log::LoreLogLevel;
use serde::Deserialize;
use serde::Deserializer;
use serde::de::Error as _;

use crate::ExporterConfig;

/// The default for [`ClientTelemetryConfig::shutdown_timeout`], in milliseconds.
pub const DEFAULT_SHUTDOWN_TIMEOUT_MILLIS: u64 = 2000;

/// Where and what a client process exports. A process with no configuration exports nothing.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientTelemetryConfig {
    /// Where the signals go. Required: without an exporter there is no telemetry.
    pub exporter: ClientExporterConfig,
    #[serde(default)]
    pub traces: ClientTraceConfig,
    #[serde(default)]
    pub metrics: ClientMetricsConfig,
    #[serde(default)]
    pub logs: ClientLogConfig,
    /// Resource attributes added to every signal.
    #[serde(default)]
    pub additional_labels: BTreeMap<String, String>,
    /// The longest a process waits for the final export when it shuts down, in milliseconds.
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown_timeout: u64,
}

fn default_shutdown_timeout() -> u64 {
    DEFAULT_SHUTDOWN_TIMEOUT_MILLIS
}

impl ClientTelemetryConfig {
    /// The longest a process waits for the final export when it shuts down.
    pub fn shutdown_timeout(&self) -> Duration {
        Duration::from_millis(self.shutdown_timeout)
    }
}

/// The OTLP endpoint and what is sent to it.
///
/// Carries no `deny_unknown_fields`, which cannot be combined with the flattened
/// [`ExporterConfig`]: a misspelt key of the exporter table is ignored.
#[derive(Clone, Debug, Deserialize)]
pub struct ClientExporterConfig {
    /// The endpoint, protocol, queue size and timeout shared with the server's exporters.
    #[serde(flatten)]
    pub exporter: ExporterConfig,
    /// Sent with every export: as gRPC metadata or as HTTP headers.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientTraceConfig {
    /// The fraction of root traces recorded. A call with a parent follows its parent's decision.
    #[serde(default = "default_sample_rate", deserialize_with = "unit_interval")]
    pub sample_rate: f64,
}

fn default_sample_rate() -> f64 {
    1.0
}

impl Default for ClientTraceConfig {
    fn default() -> Self {
        Self {
            sample_rate: default_sample_rate(),
        }
    }
}

fn unit_interval<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let rate = f64::deserialize(deserializer)?;
    if (0.0..=1.0).contains(&rate) {
        Ok(rate)
    } else {
        Err(D::Error::custom(format!(
            "sample_rate {rate} is outside [0.0, 1.0]"
        )))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientMetricsConfig {
    /// How often metrics are exported, in milliseconds.
    #[serde(
        default = "default_export_interval",
        deserialize_with = "non_zero_interval"
    )]
    pub export_interval_millis: u64,
}

fn default_export_interval() -> u64 {
    30000
}

impl Default for ClientMetricsConfig {
    fn default() -> Self {
        Self {
            export_interval_millis: default_export_interval(),
        }
    }
}

fn non_zero_interval<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    match u64::deserialize(deserializer)? {
        0 => Err(D::Error::custom("export_interval_millis must not be 0")),
        interval => Ok(interval),
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientLogConfig {
    /// Whether log lines are exported.
    #[serde(default = "default_logs_enabled")]
    pub enabled: bool,
    /// The least severe level exported. `"none"` is not a level to export at.
    #[serde(default = "default_log_level", deserialize_with = "exported_level")]
    pub level: LoreLogLevel,
}

fn default_logs_enabled() -> bool {
    true
}

fn default_log_level() -> LoreLogLevel {
    LoreLogLevel::Info
}

impl Default for ClientLogConfig {
    fn default() -> Self {
        Self {
            enabled: default_logs_enabled(),
            level: default_log_level(),
        }
    }
}

fn exported_level<'de, D: Deserializer<'de>>(deserializer: D) -> Result<LoreLogLevel, D::Error> {
    match LoreLogLevel::deserialize(deserializer)? {
        LoreLogLevel::None => Err(D::Error::custom("logs.level must name a level, not none")),
        level => Ok(level),
    }
}
