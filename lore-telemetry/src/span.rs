// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Spans recorded straight on the tracer provider, with no `tracing` subscriber and no future
//! wrapped: a span's context travels in the call's execution context instead.

use std::borrow::Cow;
use std::pin::Pin;
use std::task::Poll;
use std::time::SystemTime;

use opentelemetry::Context;
use opentelemetry::KeyValue;
use opentelemetry::trace::Span as _;
use opentelemetry::trace::SpanContext;
use opentelemetry::trace::SpanKind;
use opentelemetry::trace::Status;
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry::trace::Tracer as _;
use opentelemetry::trace::TracerProvider as _;

use crate::providers::tracer_provider;

/// The instrumentation scope of every span a client records.
const SCOPE: &str = "lore";

/// A span, started with `parent` as its parent when given, a root otherwise. `None` where no
/// tracer provider is installed.
fn start_span(
    name: Cow<'static, str>,
    kind: SpanKind,
    parent: Option<&SpanContext>,
    start: Option<SystemTime>,
    attributes: Vec<KeyValue>,
) -> Option<opentelemetry_sdk::trace::Span> {
    let tracer = tracer_provider()?.tracer(SCOPE);
    let mut builder = tracer
        .span_builder(name)
        .with_kind(kind)
        .with_attributes(attributes);
    if let Some(start) = start {
        builder = builder.with_start_time(start);
    }
    let parent = match parent {
        Some(parent) => Context::new().with_remote_span_context(parent.clone()),
        None => Context::new(),
    };
    Some(builder.start_with_context(&tracer, &parent))
}

/// The span of one command. Ends when it completes or when it is dropped, as a cancelled call
/// drops it.
pub struct OperationSpan {
    span: opentelemetry_sdk::trace::Span,
}

impl OperationSpan {
    /// Starts the span, a child of `parent` when given. `None` where no tracer provider is
    /// installed.
    pub fn start(
        name: &'static str,
        kind: SpanKind,
        parent: Option<&SpanContext>,
        attributes: Vec<KeyValue>,
    ) -> Option<Box<Self>> {
        let span = start_span(Cow::Borrowed(name), kind, parent, None, attributes)?;
        Some(Box::new(Self { span }))
    }

    /// The context that identifies this span, for its children.
    pub fn span_context(&self) -> SpanContext {
        self.span.span_context().clone()
    }

    pub fn set_attribute(&mut self, attribute: KeyValue) {
        self.span.set_attribute(attribute);
    }

    /// Ends the span with the status of the command: 0 is success, anything else an error.
    pub fn complete(mut self: Box<Self>, status: i32) {
        if status == 0 {
            self.span.set_status(Status::Ok);
        } else {
            self.span
                .set_attribute(KeyValue::new("lore.status", i64::from(status)));
            self.span
                .set_status(Status::error(format!("status {status}")));
        }
        self.span.end();
    }
}

/// Records a span that started at `start` and ends now, as a child of `parent`. A call site keeps
/// only its start time across the work it measures.
pub fn record_span(
    name: &'static str,
    parent: &SpanContext,
    start: SystemTime,
    attributes: Vec<KeyValue>,
) {
    if let Some(mut span) = start_span(
        Cow::Borrowed(name),
        SpanKind::Internal,
        Some(parent),
        Some(start),
        attributes,
    ) {
        span.end();
    }
}

/// Runs `future`, whose output is a command's status, inside the operation span `span`, and ends
/// the span with that status when it completes. A future dropped before then ends the span as the
/// span is dropped.
///
/// Adds only the span's pointer to the size of `future`, and keeps no copy of what it holds.
pub fn with_operation<F: Future<Output = i32>>(
    span: Option<Box<OperationSpan>>,
    future: F,
) -> WithOperation<F> {
    WithOperation { future, span }
}

/// The future [`with_operation`] returns.
#[pin_project::pin_project]
pub struct WithOperation<F> {
    #[pin]
    future: F,
    span: Option<Box<OperationSpan>>,
}

impl<F: Future<Output = i32>> Future for WithOperation<F> {
    type Output = i32;

    fn poll(self: Pin<&mut Self>, context: &mut std::task::Context<'_>) -> Poll<i32> {
        let this = self.project();
        let status = std::task::ready!(this.future.poll(context));
        if let Some(span) = this.span.take() {
            span.complete(status);
        }
        Poll::Ready(status)
    }
}
