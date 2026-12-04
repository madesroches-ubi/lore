// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use bytes::Bytes;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Fragment;
use lore_revision::branch::push::PushProgress;
use lore_revision::branch::push::PushQueryResult;
use lore_revision::branch::push::PushStats;
use lore_revision::immutable::*;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::repository::RemoteState;
use lore_revision::test_util::context_with_state;
use opentelemetry::Value;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::Sampler;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::SpanData;

use super::serving::Serving;
use super::serving::remote_copy;
use super::serving::serving_session;
use super::session_tests::under_globals;

const FETCH_TIME: Duration = Duration::from_millis(20);

/// The spans of the process, kept in memory. Installed once, for the tests of this file.
fn spans() -> &'static InMemorySpanExporter {
    static SPANS: OnceLock<InMemorySpanExporter> = OnceLock::new();
    SPANS.get_or_init(|| {
        let exporter = InMemorySpanExporter::default();
        lore_telemetry::set_tracer_provider(
            SdkTracerProvider::builder()
                .with_simple_exporter(exporter.clone())
                .with_sampler(Sampler::ParentBased(Box::new(Sampler::AlwaysOn)))
                .build(),
        );
        lore_telemetry::set_enabled(true);
        exporter
    })
}

/// A call's globals naming the trace `trace_id`, a sampled one.
fn globals_in_trace(trace_id: &str) -> LoreGlobalArgs {
    LoreGlobalArgs {
        trace_parent: LoreString::from_str(&format!("00-{trace_id}-b7ad6b7169203331-01")),
        ..LoreGlobalArgs::default()
    }
}

/// The `fragments.download` spans of the trace `trace_id`, oldest first.
fn download_spans(trace_id: &str) -> Vec<SpanData> {
    let mut found: Vec<SpanData> = spans()
        .get_finished_spans()
        .expect("the spans are readable")
        .into_iter()
        .filter(|span| {
            span.name == "fragments.download"
                && span.span_context.trace_id().to_string() == trace_id
        })
        .collect();
    found.sort_by_key(|span| span.start_time);
    found
}

fn number(span: &SpanData, key: &str) -> f64 {
    match span
        .attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == key)
        .unwrap_or_else(|| panic!("the span has {key}"))
        .value
    {
        Value::I64(value) => value as f64,
        Value::F64(value) => value,
        ref other => panic!("{key} is {other:?}"),
    }
}

/// A download span reports the count, sum, shortest and longest of the round trips its fetches
/// took, which the clock the fetches run on decides.
#[tokio::test(start_paused = true)]
async fn a_download_span_reports_the_round_trips_of_its_fetches() {
    let exporter = spans();
    let trace_id = "11111111111111111111111111111111";
    let (source, address, _) = remote_copy(b"content fetched under a span", 0x71, 0).await;
    let cached = context_with_state(RemoteState::Offline).await;
    let (session, _) = serving_session(
        &source,
        Serving {
            delay: Some(FETCH_TIME),
            ..Serving::default()
        },
    )
    .await;

    let outcome = under_globals(globals_in_trace(trace_id), || {
        cache_through(cached, session, None, vec![address], false)
    })
    .await;

    assert!(outcome.failure.is_none(), "{:?}", outcome.failure);
    let found = download_spans(trace_id);
    assert_eq!(found.len(), 1, "{:?}", exporter.get_finished_spans());
    let trips = number(&found[0], "lore.remote.round_trips");
    assert_eq!(trips as usize, outcome.fragments);
    assert_eq!(
        number(&found[0], "lore.remote.duration.sum_ms"),
        trips * 20.0
    );
    assert_eq!(number(&found[0], "lore.remote.duration.min_ms"), 20.0);
    assert_eq!(number(&found[0], "lore.remote.duration.max_ms"), 20.0);
}

/// Two batches of one call each report their own round trips: a span takes the statistics it
/// reports, so the next starts from none.
#[tokio::test(start_paused = true)]
async fn two_batches_report_only_their_own_round_trips() {
    let trace_id = "22222222222222222222222222222222";
    let serving = || Serving {
        delay: Some(FETCH_TIME),
        ..Serving::default()
    };
    let (first_source, first_address, _) = remote_copy(b"the first batch", 0x72, 0).await;
    let (second_source, second_address, _) = remote_copy(b"the second batch", 0x73, 0).await;
    let (first_session, _) = serving_session(&first_source, serving()).await;
    let (second_session, _) = serving_session(&second_source, serving()).await;
    let cached = context_with_state(RemoteState::Offline).await;

    let (first, second) = under_globals(globals_in_trace(trace_id), || async {
        let first = cache_through(
            cached.clone(),
            first_session,
            None,
            vec![first_address],
            false,
        )
        .await;
        let second = cache_through(cached, second_session, None, vec![second_address], false).await;
        (first, second)
    })
    .await;

    let found = download_spans(trace_id);
    assert_eq!(found.len(), 2);
    assert_eq!(
        number(&found[0], "lore.remote.round_trips") as usize,
        first.fragments
    );
    assert_eq!(
        number(&found[1], "lore.remote.round_trips") as usize,
        second.fragments
    );
}

/// Batches of one call that run at once each report only their own round trips, however they
/// interleave: the shorter batch ends while the longer one has already made a round trip.
#[tokio::test(start_paused = true)]
async fn concurrent_batches_report_only_their_own_round_trips() {
    let trace_id = "33333333333333333333333333333333";
    let (short_source, short_address, _) = remote_copy(b"the short batch", 0x74, 0).await;
    let (long_source, first_address, _) = remote_copy(b"the long batch", 0x75, 0).await;
    let content: &'static [u8] = b"the long batch, second fragment";
    let second_address = Address {
        hash: lore_storage::hash::hash_slice(content),
        context: Context::from([0x75; 16]),
    };
    long_source
        .immutable_store()
        .put(
            long_source.id,
            second_address,
            Fragment {
                flags: 0,
                size_payload: content.len() as u32,
                size_content: content.len() as u64,
            },
            Some(Bytes::from_static(content)),
            false,
        )
        .await
        .expect("the second fragment is stored");
    let (short_session, _) = serving_session(
        &short_source,
        Serving {
            delay: Some(Duration::from_millis(30)),
            ..Serving::default()
        },
    )
    .await;
    let (long_session, _) = serving_session(
        &long_source,
        Serving {
            delay: Some(FETCH_TIME),
            ..Serving::default()
        },
    )
    .await;
    let cached = context_with_state(RemoteState::Offline).await;
    // One permit makes the long batch fetch its fragments one after the other: its first round
    // trip ends at 20ms, before the short batch ends at 30ms, and its second at 40ms.
    let permits = Arc::new(tokio::sync::Semaphore::new(1));

    let (short, long) = under_globals(globals_in_trace(trace_id), || {
        futures::future::join(
            cache_through(
                cached.clone(),
                short_session,
                None,
                vec![short_address],
                false,
            ),
            cache_through(
                cached.clone(),
                long_session,
                Some(permits),
                vec![first_address, second_address],
                false,
            ),
        )
    })
    .await;

    assert!(short.failure.is_none(), "{:?}", short.failure);
    assert!(long.failure.is_none(), "{:?}", long.failure);
    let found = download_spans(trace_id);
    assert_eq!(found.len(), 2);
    let report = |fragments: usize| {
        found
            .iter()
            .find(|span| number(span, "lore.fragments") as usize == fragments)
            .unwrap_or_else(|| panic!("a span of {fragments} fragments"))
    };
    assert_eq!(number(report(1), "lore.remote.round_trips"), 1.0);
    assert_eq!(number(report(1), "lore.remote.duration.sum_ms"), 30.0);
    assert_eq!(number(report(2), "lore.remote.round_trips"), 2.0);
    assert_eq!(number(report(2), "lore.remote.duration.sum_ms"), 40.0);
}

/// An upload span reports the fragments and payload bytes the pushes' puts sent, and the round
/// trips of those puts, which the clock the puts run on decides.
#[tokio::test(start_paused = true)]
async fn an_upload_span_reports_the_fragments_bytes_and_round_trips_of_its_puts() {
    let trace_id = "44444444444444444444444444444444";
    let local = context_with_state(RemoteState::Offline).await;
    let payloads: [(&[u8], u8); 2] = [(b"the first payload", 0x76), (b"the second payload!", 0x77)];
    let mut absent = vec![];
    for (content, seed) in payloads {
        let address = Address {
            hash: lore_storage::hash::hash_slice(content),
            context: Context::from([seed; 16]),
        };
        local
            .immutable_store()
            .put(
                local.id,
                address,
                Fragment {
                    flags: 0,
                    size_payload: content.len() as u32,
                    size_content: content.len() as u64,
                },
                Some(Bytes::from_static(content)),
                false,
            )
            .await
            .expect("the payload is stored");
        absent.push(address);
    }
    let (session, remote) = serving_session(
        &local,
        Serving {
            delay: Some(FETCH_TIME),
            accepts_puts: true,
            ..Serving::default()
        },
    )
    .await;

    let pushed = under_globals(globals_in_trace(trace_id), || {
        lore_revision::branch::push::push_fragments(
            local.clone(),
            session,
            PushQueryResult {
                absent,
                ..PushQueryResult::default()
            },
            Arc::new(PushProgress::new(Arc::new(PushStats::new(false)))),
        )
    })
    .await;

    assert!(pushed.is_ok(), "{pushed:?}");
    assert_eq!(remote.puts(), 2);
    let found: Vec<SpanData> = spans()
        .get_finished_spans()
        .expect("the spans are readable")
        .into_iter()
        .filter(|span| {
            span.name == "fragments.upload" && span.span_context.trace_id().to_string() == trace_id
        })
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(number(&found[0], "lore.fragments"), 2.0);
    assert_eq!(
        number(&found[0], "lore.bytes"),
        (payloads[0].0.len() + payloads[1].0.len()) as f64
    );
    assert_eq!(number(&found[0], "lore.remote.round_trips"), 2.0);
    assert_eq!(number(&found[0], "lore.remote.duration.sum_ms"), 40.0);
    assert_eq!(number(&found[0], "lore.remote.duration.min_ms"), 20.0);
    assert_eq!(number(&found[0], "lore.remote.duration.max_ms"), 20.0);
}
