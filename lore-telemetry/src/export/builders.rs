// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::time::Duration;

use lore_error_set::prelude::*;
use opentelemetry_otlp::LogExporter;
use opentelemetry_otlp::MetricExporter;
use opentelemetry_otlp::SpanExporter;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::WithTonicConfig;
use opentelemetry_sdk::metrics::Temporality;
use tonic::metadata::MetadataKey;
use tonic::metadata::MetadataMap;
use tonic::metadata::MetadataValue;

use super::LOGS_PATH;
use super::METRICS_PATH;
use super::NetHttpClient;
use super::TRACES_PATH;
use super::signal_endpoint;
use crate::ClientExporterConfig;
use crate::ExporterProtocol;
use crate::TelemetryError;

/// Builds an OTLP exporter with the net runtime current.
///
/// An exporter's tonic channel runs its connection tasks on the runtime current when it is built,
/// and every reconnect resolves the collector's address on that runtime's blocking pool. Built on
/// net, export keeps working while long-running work holds the core blocking pool.
fn on_net_runtime<T>(build: impl FnOnce() -> T) -> T {
    let _net = lore_base::runtime::net_runtime().enter();
    build()
}

fn timeout(config: &ClientExporterConfig) -> Duration {
    Duration::from_millis(config.exporter.timeout)
}

/// The headers of `config` as gRPC metadata.
fn metadata(config: &ClientExporterConfig) -> Result<MetadataMap, TelemetryError> {
    let mut metadata = MetadataMap::with_capacity(config.headers.len());
    for (name, value) in &config.headers {
        let key = MetadataKey::from_bytes(name.as_bytes())
            .internal("Invalid telemetry exporter header name")?;
        let value = MetadataValue::try_from(value.as_str())
            .internal("Invalid telemetry exporter header value")?;
        metadata.insert(key, value);
    }
    Ok(metadata)
}

/// The headers of `config` as HTTP headers.
fn headers(config: &ClientExporterConfig) -> HashMap<String, String> {
    config
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Builds the OTLP span exporter. A gRPC exporter is built on the net runtime, and an HTTP
/// exporter's client sends its requests there.
pub fn span_exporter(config: &ClientExporterConfig) -> Result<SpanExporter, TelemetryError> {
    let endpoint = &config.exporter.endpoint;
    let exporter = match config.exporter.protocol {
        ExporterProtocol::Grpc => {
            let metadata = metadata(config)?;
            on_net_runtime(|| {
                SpanExporter::builder()
                    .with_tonic()
                    .with_endpoint(endpoint.clone())
                    .with_timeout(timeout(config))
                    .with_metadata(metadata)
                    .build()
            })
        }
        ExporterProtocol::HttpProtobuf => SpanExporter::builder()
            .with_http()
            .with_http_client(NetHttpClient::new(timeout(config))?)
            .with_endpoint(signal_endpoint(endpoint, TRACES_PATH))
            .with_headers(headers(config))
            .build(),
    }
    .internal("Failed to build OTLP span exporter")?;
    Ok(exporter)
}

/// Builds the OTLP log exporter, as [`span_exporter`] builds the span exporter.
pub fn log_exporter(config: &ClientExporterConfig) -> Result<LogExporter, TelemetryError> {
    let endpoint = &config.exporter.endpoint;
    let exporter = match config.exporter.protocol {
        ExporterProtocol::Grpc => {
            let metadata = metadata(config)?;
            on_net_runtime(|| {
                LogExporter::builder()
                    .with_tonic()
                    .with_endpoint(endpoint.clone())
                    .with_timeout(timeout(config))
                    .with_metadata(metadata)
                    .build()
            })
        }
        ExporterProtocol::HttpProtobuf => LogExporter::builder()
            .with_http()
            .with_http_client(NetHttpClient::new(timeout(config))?)
            .with_endpoint(signal_endpoint(endpoint, LOGS_PATH))
            .with_headers(headers(config))
            .build(),
    }
    .internal("Failed to build OTLP log exporter")?;
    Ok(exporter)
}

/// Builds the OTLP metric exporter, as [`span_exporter`] builds the span exporter. It exports
/// delta temporality: each point is the increment of its interval, so a sum over any window and
/// any set of processes is a plain sum, and the SDK forgets a series once it is exported.
pub fn metric_exporter(config: &ClientExporterConfig) -> Result<MetricExporter, TelemetryError> {
    let endpoint = &config.exporter.endpoint;
    let exporter = match config.exporter.protocol {
        ExporterProtocol::Grpc => {
            let metadata = metadata(config)?;
            on_net_runtime(|| {
                MetricExporter::builder()
                    .with_tonic()
                    .with_endpoint(endpoint.clone())
                    .with_timeout(timeout(config))
                    .with_metadata(metadata)
                    .with_temporality(Temporality::Delta)
                    .build()
            })
        }
        ExporterProtocol::HttpProtobuf => MetricExporter::builder()
            .with_http()
            .with_http_client(NetHttpClient::new(timeout(config))?)
            .with_endpoint(signal_endpoint(endpoint, METRICS_PATH))
            .with_headers(headers(config))
            .with_temporality(Temporality::Delta)
            .build(),
    }
    .internal("Failed to build OTLP metric exporter")?;
    Ok(exporter)
}
