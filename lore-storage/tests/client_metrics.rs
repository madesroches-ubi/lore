// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `lore.client` instruments report the process-wide transfer counters, as the increment of
//! each export interval.
//!
//! In a process of its own: the meter provider and the counters it reads are process-wide.

use std::sync::atomic::Ordering;
use std::time::Duration;

use lore_storage::client_metrics::REMOTE_PUT_BYTES;
use lore_storage::client_metrics::count_remote_put;
use lore_storage::read::LOCAL_FRAGMENT_READS;
use lore_storage::read::REMOTE_FETCH_BYTES;
use lore_storage::read::REMOTE_FETCH_FRAGMENTS;
use lore_storage::read::REMOTE_FRAGMENT_READS;
use lore_storage::read::count_local_reads;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporterBuilder;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;

/// The points the last export holds of the counter `name`, as the value of each attribute value.
fn exported(exporter: &InMemoryMetricExporter, name: &str) -> Vec<(String, u64)> {
    let mut points = Vec::new();
    for resource in exporter.get_finished_metrics().expect("the metrics") {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics().filter(|metric| metric.name() == name) {
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    panic!("{name} is not a u64 sum");
                };
                assert_eq!(sum.temporality(), Temporality::Delta);
                for point in sum.data_points() {
                    let attribute = point
                        .attributes()
                        .next()
                        .map_or_else(String::new, |attribute| attribute.value.to_string());
                    points.push((attribute, point.value()));
                }
            }
        }
    }
    points.sort();
    points
}

#[test]
fn the_instruments_report_each_interval_as_an_increment() {
    let exporter = InMemoryMetricExporterBuilder::new()
        .with_temporality(Temporality::Delta)
        .build();
    let reader = PeriodicReader::builder(exporter.clone())
        .with_interval(Duration::from_secs(3600))
        .build();
    let provider = SdkMeterProvider::builder().with_reader(reader).build();
    lore_telemetry::set_meter_provider(provider.clone());
    lore_storage::client_metrics::register();
    lore_telemetry::set_enabled(true);

    REMOTE_FETCH_BYTES.fetch_add(100, Ordering::Relaxed);
    REMOTE_FETCH_FRAGMENTS.fetch_add(2, Ordering::Relaxed);
    REMOTE_FRAGMENT_READS.fetch_add(2, Ordering::Relaxed);
    count_remote_put(40);
    count_local_reads(7);
    provider.force_flush().expect("the first flush");

    assert_eq!(
        exported(&exporter, "lore.client.transfer.bytes"),
        [("download".to_owned(), 100), ("upload".to_owned(), 40)]
    );
    assert_eq!(
        exported(&exporter, "lore.client.transfer.fragments"),
        [("download".to_owned(), 2), ("upload".to_owned(), 1)]
    );
    assert_eq!(
        exported(&exporter, "lore.client.fragment.reads"),
        [("local".to_owned(), 7), ("remote".to_owned(), 2)]
    );

    // One more increment of each, and the second export holds that increment, not the total.
    exporter.reset();
    REMOTE_FETCH_BYTES.fetch_add(5, Ordering::Relaxed);
    count_remote_put(3);
    count_local_reads(1);
    provider.force_flush().expect("the second flush");
    assert_eq!(
        exported(&exporter, "lore.client.transfer.bytes"),
        [("download".to_owned(), 5), ("upload".to_owned(), 3)]
    );
    assert_eq!(
        exported(&exporter, "lore.client.fragment.reads")
            .iter()
            .find(|(source, _)| source == "local")
            .map(|(_, value)| *value),
        Some(1)
    );
    assert_eq!(REMOTE_PUT_BYTES.load(Ordering::Relaxed), 43);

    // A local hit is counted only while telemetry is enabled, so a client that exports nothing
    // pays one branch.
    lore_telemetry::set_enabled(false);
    let before = LOCAL_FRAGMENT_READS.load(Ordering::Relaxed);
    count_local_reads(5);
    assert_eq!(LOCAL_FRAGMENT_READS.load(Ordering::Relaxed), before);
}
