// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Spans over the remote transfers of a call, recorded once the transfer has ended.
//!
//! A call site keeps only its start time across the transfer, so a transfer's future holds 16
//! bytes for it and none of the span.

use std::borrow::Borrow;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::SystemTime;

use lore_telemetry::RoundTripSnapshot;
use lore_telemetry::RoundTripStats;
use lore_telemetry::TransferDirection;
use opentelemetry::KeyValue;
use pin_project::pin_project;

use crate::runtime::try_execution_context;

/// The moment a transfer starts, `None` where telemetry is off.
pub(crate) fn transfer_started() -> Option<SystemTime> {
    lore_telemetry::enabled().then(SystemTime::now)
}

/// The round trip statistics of the running call, `None` where telemetry is off or no call runs.
pub(crate) fn round_trip_stats() -> Option<Arc<RoundTripStats>> {
    if !lore_telemetry::enabled() {
        return None;
    }
    try_execution_context().map(|execution| execution.round_trips().clone())
}

/// Runs `round_trip`, one remote round trip, and records how long it took in `stats` where there
/// are any.
///
/// A future of its own rather than an `async fn`, which would hold its argument a second time.
pub(crate) fn timed_round_trip<S: Borrow<RoundTripStats>, F: Future>(
    stats: Option<S>,
    direction: TransferDirection,
    round_trip: F,
) -> Timed<S, F> {
    Timed {
        start: stats.as_ref().map(|_| tokio::time::Instant::now()),
        stats,
        direction,
        round_trip,
    }
}

/// Runs `fetch`, one remote fetch, and records how long it took in `stats` where given.
pub(crate) fn timed_download<F: Future>(
    stats: Option<Arc<RoundTripStats>>,
    fetch: F,
) -> Timed<Arc<RoundTripStats>, F> {
    timed_round_trip(stats, TransferDirection::Download, fetch)
}

/// A round trip that records its duration in the statistics it was given, once it ends.
#[pin_project]
pub(crate) struct Timed<S, F> {
    stats: Option<S>,
    direction: TransferDirection,
    start: Option<tokio::time::Instant>,
    #[pin]
    round_trip: F,
}

impl<S: Borrow<RoundTripStats>, F: Future> Future for Timed<S, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.project();
        let output = std::task::ready!(this.round_trip.poll(context));
        if let (Some(stats), Some(start)) = (this.stats.as_ref(), this.start.take()) {
            stats.borrow().record(*this.direction, start.elapsed());
        }
        Poll::Ready(output)
    }
}

/// Records the span `name`, a transfer in `direction` that started at `started`, as a child of the
/// span of the running call. Takes the call's round trip statistics of `direction` into the
/// span's attributes, with `attributes`. Records nothing where `started` is `None` or the call
/// has no span.
pub(crate) fn record_transfer_span(
    name: &'static str,
    direction: TransferDirection,
    started: Option<SystemTime>,
    mut attributes: Vec<KeyValue>,
) {
    let Some(started) = started else {
        return;
    };
    let Some(execution) = try_execution_context() else {
        return;
    };
    let Some(trace) = execution.trace() else {
        return;
    };
    let round_trips = execution
        .round_trips_if_recorded()
        .map_or_else(RoundTripSnapshot::default, |stats| stats.take(direction));
    attributes.extend(round_trip_attributes(&round_trips));
    lore_telemetry::record_span(name, trace, started, attributes);
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn round_trip_attributes(round_trips: &RoundTripSnapshot) -> [KeyValue; 4] {
    [
        KeyValue::new(
            "lore.remote.round_trips",
            i64::try_from(round_trips.count).unwrap_or(i64::MAX),
        ),
        KeyValue::new("lore.remote.duration.sum_ms", milliseconds(round_trips.sum)),
        KeyValue::new("lore.remote.duration.min_ms", milliseconds(round_trips.min)),
        KeyValue::new("lore.remote.duration.max_ms", milliseconds(round_trips.max)),
    ]
}
