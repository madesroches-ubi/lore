// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Shutting telemetry down against a listener that accepts connections and never answers returns within the shutdown timeout, not the export
//! timeout.
//!
//! In a process of its own: `init` runs once per process, and shutdown stops its providers.

mod telemetry_support;

use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use lore::telemetry::Process;
use lore_telemetry::ClientTelemetryConfig;
use lore_telemetry::trace_context::parse_trace_context;
use opentelemetry::KeyValue;
use telemetry_support::Answer;
use telemetry_support::Collector;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

#[test]
fn shutdown_returns_within_its_timeout() {
    let collector = Collector::start(Answer::Never);
    let endpoint = collector.endpoint();
    let config: ClientTelemetryConfig = toml::from_str(&format!(
        "shutdown_timeout = 500\n[exporter]\nendpoint = \"{endpoint}\"\n\
         protocol = \"http/protobuf\"\nqueue_size = 16\ntimeout = 60000\n"
    ))
    .expect("the configuration parses");
    lore::telemetry::init(&config, Process::Cli).expect("telemetry is set up");
    let parent = parse_trace_context(
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        "",
    )
    .expect("a valid parent");
    lore_telemetry::record_span(
        "queued",
        &parent,
        SystemTime::now(),
        vec![KeyValue::new("lore.test", true)],
    );

    let started = Instant::now();
    lore::telemetry::shutdown(SHUTDOWN_TIMEOUT);
    let elapsed = started.elapsed();

    assert!(
        elapsed < SHUTDOWN_TIMEOUT + Duration::from_secs(2),
        "shutdown took {elapsed:?}, past its timeout of {SHUTDOWN_TIMEOUT:?}"
    );
}
