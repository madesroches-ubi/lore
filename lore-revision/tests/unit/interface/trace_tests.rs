// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::relay::EventDispatcher;

const TRACE_PARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

fn globals_with_trace(trace_parent: &str) -> LoreGlobalArgs {
    LoreGlobalArgs {
        trace_parent: LoreString::from_str(trace_parent),
        ..Default::default()
    }
}

/// A call whose arguments carry a `traceparent` runs in that span, and the service's copy of the
/// call runs in it too.
#[test]
fn a_call_carrying_a_trace_parent_runs_in_its_span() {
    let context =
        ExecutionContext::new_client(globals_with_trace(TRACE_PARENT), EventDispatcher::new(None));
    let trace = context.trace().expect("the traceparent names a span");
    assert_eq!(
        trace.trace_id().to_string(),
        "0af7651916cd43dd8448eb211c80319c"
    );
    assert_eq!(trace.span_id().to_string(), "b7ad6b7169203331");

    let serving = context.serving(globals_with_trace(""), None);
    assert_eq!(
        serving.trace().map(|trace| trace.span_id()),
        Some(trace.span_id())
    );
}

/// A call with no `traceparent`, or text that isn't one, has no span.
#[test]
fn a_call_without_a_valid_trace_parent_has_no_span() {
    for text in ["", "not a traceparent"] {
        let context =
            ExecutionContext::new_client(globals_with_trace(text), EventDispatcher::new(None));
        assert!(context.trace().is_none(), "{text:?}");
    }
}

/// The round trip statistics are allocated by the first call that records one, so a client that
/// exports nothing never holds the set.
#[test]
fn the_round_trip_statistics_are_allocated_on_first_use() {
    let context = ExecutionContext::new_client(Default::default(), EventDispatcher::new(None));
    assert!(context.round_trips_if_recorded().is_none());
    context.round_trips();
    assert!(context.round_trips_if_recorded().is_some());
}
