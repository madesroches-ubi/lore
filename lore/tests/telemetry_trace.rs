// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The operation span of a command, and the spans recorded under it.
//!
//! In a process of its own: the tracer provider is process-wide, and these tests install their own.

mod telemetry_support;

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;

use lore::call_delegation::dispatch_call;
use lore::call_delegation::dispatch_command;
use lore::remote::command::LoreCommand;
use lore::remote::message::MessageToServer;
use lore::service::LoreServiceStatusArgs;
use lore_base::env::CallEnvironment;
use lore_revision::interface::LoreGlobalArgs;
use lore_telemetry::trace_context::parse_trace_context;
use opentelemetry::KeyValue;
use opentelemetry::trace::SpanId;
use opentelemetry::trace::SpanKind;
use opentelemetry::trace::Status;
use opentelemetry_sdk::trace::SpanData;
use serial_test::serial;

const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT_ID: &str = "00f067aa0ba902b7";

fn parent() -> String {
    format!("00-{TRACE_ID}-{PARENT_ID}-01")
}

fn globals_under_parent() -> LoreGlobalArgs {
    LoreGlobalArgs {
        trace_parent: parent().into(),
        ..Default::default()
    }
}

fn attribute(span: &SpanData, key: &str) -> Option<opentelemetry::Value> {
    span.attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == key)
        .map(|attribute| attribute.value.clone())
}

/// Runs `service status` through `dispatch_call` with a handler that returns `status` having
/// recorded the `trace_parent` the call carries.
async fn dispatch(globals: LoreGlobalArgs, status: i32) -> (i32, String) {
    let observed = Arc::new(Mutex::new(String::new()));
    let seen = observed.clone();
    let result = dispatch_call(
        globals,
        LoreServiceStatusArgs {},
        None,
        move |globals, _args, _callback| {
            *seen.lock().unwrap() = globals.trace_parent.to_string();
            async move { status }
        },
    )
    .await;
    let observed = observed.lock().unwrap().clone();
    (result, observed)
}

/// A command gets one span named after it, under the span its `trace_parent` names, and the
/// handler reads the span's own context in the globals.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_command_gets_one_span_under_its_parent() {
    let exporter = telemetry_support::install_tracer();

    let (status, seen_by_handler) = dispatch(globals_under_parent(), 0).await;

    assert_eq!(status, 0);
    let spans = exporter.get_finished_spans().expect("the spans");
    assert_eq!(spans.len(), 1);
    let span = &spans[0];
    assert_eq!(span.name, "service.status");
    assert_eq!(span.span_kind, SpanKind::Internal);
    assert_eq!(span.span_context.trace_id().to_string(), TRACE_ID);
    assert_eq!(span.parent_span_id.to_string(), PARENT_ID);
    assert_eq!(span.status, Status::Ok);
    assert_eq!(
        attribute(span, "lore.operation"),
        Some("service.status".into())
    );
    assert_eq!(attribute(span, "lore.relayed"), Some(false.into()));
    assert_eq!(
        seen_by_handler,
        format!("00-{TRACE_ID}-{}-01", span.span_context.span_id()),
        "the handler reads the new span's context"
    );
}

/// A parent that does not parse is ignored: the span is a root, and the call still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn an_invalid_parent_gives_a_root_span() {
    let exporter = telemetry_support::install_tracer();
    let globals = LoreGlobalArgs {
        trace_parent: "garbage".into(),
        ..Default::default()
    };

    let (status, _) = dispatch(globals, 0).await;

    assert_eq!(status, 0);
    let spans = exporter.get_finished_spans().expect("the spans");
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].parent_span_id, SpanId::INVALID);
}

/// A call that fails ends its span with an error and the status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_failing_command_ends_its_span_with_an_error() {
    let exporter = telemetry_support::install_tracer();

    let (status, _) = dispatch(globals_under_parent(), 79).await;

    assert_eq!(status, 79);
    let spans = exporter.get_finished_spans().expect("the spans");
    assert!(matches!(spans[0].status, Status::Error { .. }));
    assert_eq!(attribute(&spans[0], "lore.status"), Some(79_i64.into()));
}

/// A call whose future is dropped, as a cancelled one is, still ends its span.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_dropped_call_still_ends_its_span() {
    let exporter = telemetry_support::install_tracer();

    let call = dispatch_call(
        globals_under_parent(),
        LoreServiceStatusArgs {},
        None,
        |_globals, _args, _callback| std::future::pending::<i32>(),
    );
    let timed_out = tokio::time::timeout(Duration::from_millis(50), call).await;

    assert!(timed_out.is_err(), "the call never completes");
    let spans = exporter.get_finished_spans().expect("the spans");
    assert_eq!(spans.len(), 1, "the dropped call's span ended");
    assert_eq!(spans[0].status, Status::Unset);
}

/// A command run through `dispatch_command`, the entry of the C API's asynchronous functions,
/// gets its span from its variant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn dispatch_command_names_the_span_after_the_variant() {
    let exporter = telemetry_support::install_tracer();

    let _ = dispatch_command(
        globals_under_parent(),
        LoreCommand::ServiceStatus(Default::default()),
        None,
    )
    .await;

    let spans = exporter.get_finished_spans().expect("the spans");
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, "service.status");
    assert_eq!(spans[0].parent_span_id.to_string(), PARENT_ID);
}

/// A call that names no correlation id gets one when its span starts, which the span and the
/// globals the call carries on share.
#[test]
#[serial]
fn the_operation_span_and_the_globals_share_a_generated_correlation_id() {
    let exporter = telemetry_support::install_tracer();
    let mut globals = LoreGlobalArgs::default();

    let span = lore::telemetry::start_operation("service.status", SpanKind::Internal, &mut globals)
        .expect("telemetry is on");
    span.complete(0);

    assert!(!globals.correlation_id.is_empty());
    let spans = exporter.get_finished_spans().expect("the spans");
    assert_eq!(spans.len(), 1);
    assert_eq!(
        attribute(&spans[0], "lore.correlation_id"),
        Some(opentelemetry::Value::from(
            globals.correlation_id.to_string()
        ))
    );

    let mut named = LoreGlobalArgs {
        correlation_id: "given".into(),
        ..Default::default()
    };
    let _ = lore::telemetry::start_operation("service.status", SpanKind::Internal, &mut named);
    assert_eq!(named.correlation_id.to_string(), "given");
}

/// The service's span is a `Server` child of the span of the call that was relayed to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_service_span_is_a_server_child_of_the_client_span() {
    let exporter = telemetry_support::install_tracer();
    let mut globals = globals_under_parent();
    let client =
        lore::telemetry::start_operation("service.status", SpanKind::Internal, &mut globals)
            .expect("telemetry is on");
    let client_context = client.span_context();

    let message = MessageToServer {
        globals,
        command: LoreCommand::ServiceStatus(Default::default()),
        environment: CallEnvironment::capture(),
    };
    let _ = message.invoke(None).await;
    client.complete(0);

    let spans = exporter.get_finished_spans().expect("the spans");
    assert_eq!(spans.len(), 2);
    let server = spans
        .iter()
        .find(|span| span.span_kind == SpanKind::Server)
        .expect("the service's span");
    assert_eq!(server.parent_span_id, client_context.span_id());
    assert_eq!(server.span_context.trace_id(), client_context.trace_id());
    assert_eq!(attribute(server, "lore.relayed"), None);
}

/// A span recorded after the fact has the parent, start time and attributes it is given.
#[test]
#[serial]
fn a_recorded_span_has_what_it_is_given() {
    let exporter = telemetry_support::install_tracer();
    let parent = parse_trace_context(&parent(), "").expect("a valid parent");
    let start = SystemTime::now() - Duration::from_secs(3);

    lore_telemetry::record_span(
        "fragments.download",
        &parent,
        start,
        vec![KeyValue::new("lore.fragments", 3_i64)],
    );

    let spans = exporter.get_finished_spans().expect("the spans");
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, "fragments.download");
    assert_eq!(spans[0].parent_span_id, parent.span_id());
    assert_eq!(spans[0].span_context.trace_id(), parent.trace_id());
    assert_eq!(spans[0].start_time, start);
    assert_eq!(attribute(&spans[0], "lore.fragments"), Some(3_i64.into()));
}
