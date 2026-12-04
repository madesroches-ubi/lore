// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Log lines reach the logger provider through the library's one log callback.
//!
//! In a process of its own: `init` runs once per process, and the callback and level it sets are
//! process-wide. This process never calls `lore_log_configure`.

mod telemetry_support;

use lore::remote::call::ServiceCallError;
use lore::telemetry::Process;
use lore_base::log::LoreLogLevel;
use lore_base::lore_info;
use lore_base::lore_warn;
use lore_revision::interface::LoreGlobalArgs;
use lore_telemetry::ClientTelemetryConfig;
use opentelemetry::logs::AnyValue;
use opentelemetry::logs::Severity;
use opentelemetry_sdk::logs::SdkLogRecord;

const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const SPAN_ID: &str = "00f067aa0ba902b7";

fn attribute(record: &SdkLogRecord, key: &str) -> Option<AnyValue> {
    record
        .attributes_iter()
        .find(|(name, _)| name.as_str() == key)
        .map(|(_, value)| value.clone())
}

/// A host that never configured logging still exports at the configured level, inside a call the
/// records carry the call's trace and span, and outside one they carry neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warnings_are_exported_with_the_trace_of_the_call() {
    let config: ClientTelemetryConfig = toml::from_str(
        "[exporter]\nendpoint = \"http://127.0.0.1:9\"\nprotocol = \"http/protobuf\"\n\
         queue_size = 16\ntimeout = 1000\n[logs]\nlevel = \"warn\"\n",
    )
    .expect("the configuration parses");
    assert!(lore_base::log::log_callback().is_none());
    lore::telemetry::init(&config, Process::Cli).expect("telemetry is set up");
    assert!(
        lore_base::log::log_callback().is_some(),
        "the library's callback is installed"
    );
    assert_eq!(lore_base::log::log_level(), LoreLogLevel::Warn);
    let exporter = telemetry_support::install_logger();

    let globals = LoreGlobalArgs {
        trace_parent: format!("00-{TRACE_ID}-{SPAN_ID}-01").into(),
        correlation_id: "correlation".into(),
        ..Default::default()
    };
    let status = lore::call::no_repository_call(globals, None, (), "logs_test", |()| async move {
        lore_warn!("a warning inside the call");
        lore_info!("an information line below the level");
        Ok::<(), ServiceCallError>(())
    })
    .await;
    assert_eq!(status, 0);
    lore_warn!("a warning outside any call");

    let logs = exporter.get_emitted_logs().expect("the records");
    let records: Vec<&SdkLogRecord> = logs.iter().map(|log| &log.record).collect();
    let body = |record: &SdkLogRecord| match record.body() {
        Some(AnyValue::String(text)) => text.as_str().to_owned(),
        other => panic!("unexpected body {other:?}"),
    };
    assert!(
        records
            .iter()
            .all(|record| !body(record).contains("information line")),
        "a line below the level is dropped"
    );

    let inside = records
        .iter()
        .find(|record| body(record) == "a warning inside the call")
        .expect("the warning inside the call is exported");
    assert_eq!(inside.severity_number(), Some(Severity::Warn));
    let trace = inside.trace_context().expect("the call's trace");
    assert_eq!(trace.trace_id.to_string(), TRACE_ID);
    assert_eq!(trace.span_id.to_string(), SPAN_ID);
    assert!(attribute(inside, "code.namespace").is_some());
    assert_eq!(
        attribute(inside, "lore.correlation_id"),
        Some(AnyValue::String("correlation".into()))
    );

    let outside = records
        .iter()
        .find(|record| body(record) == "a warning outside any call")
        .expect("the warning outside a call is exported");
    assert!(outside.trace_context().is_none());
    assert!(attribute(outside, "lore.correlation_id").is_none());
}
