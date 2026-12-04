// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `lore.client` instruments of a client process: what its fragment reads and transfers cost.
//!
//! Each is an observable counter over a process-wide atomic, so the transfer paths pay one
//! relaxed add and the SDK reads the atomics when it collects.

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use lore_telemetry::InstrumentProvider;
use opentelemetry::KeyValue;

use crate::read::LOCAL_FRAGMENT_READS;
use crate::read::REMOTE_FETCH_BYTES;
use crate::read::REMOTE_FETCH_FRAGMENTS;
use crate::read::REMOTE_FRAGMENT_READS;

/// Process-wide count of payload bytes uploaded to a remote by a push's upload loop.
pub static REMOTE_PUT_BYTES: AtomicU64 = AtomicU64::new(0);

/// Process-wide count of fragments uploaded to a remote by a push's upload loop.
pub static REMOTE_PUT_FRAGMENTS: AtomicU64 = AtomicU64::new(0);

/// Counts one fragment of `bytes` payload bytes uploaded to a remote.
pub fn count_remote_put(bytes: u64) {
    REMOTE_PUT_BYTES.fetch_add(bytes, Ordering::Relaxed);
    REMOTE_PUT_FRAGMENTS.fetch_add(1, Ordering::Relaxed);
}

struct ClientMetrics;

impl InstrumentProvider for ClientMetrics {
    fn namespace(&self) -> &'static str {
        "lore.client"
    }
}

fn observe(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

/// Creates the `lore.client` instruments on the meter provider current now, so the provider is
/// installed first.
pub fn register() {
    let provider = ClientMetrics;
    let meter = provider.meter();

    meter
        .u64_observable_counter(provider.scope_name("fragment.reads"))
        .with_description("Fragment reads, by where they were served from")
        .with_callback(|observer| {
            observer.observe(
                observe(&LOCAL_FRAGMENT_READS),
                &[KeyValue::new("source", "local")],
            );
            observer.observe(
                observe(&REMOTE_FRAGMENT_READS),
                &[KeyValue::new("source", "remote")],
            );
        })
        .build();

    meter
        .u64_observable_counter(provider.scope_name("transfer.bytes"))
        .with_unit("By")
        .with_description("Payload bytes transferred to and from a remote")
        .with_callback(|observer| {
            observer.observe(
                observe(&REMOTE_FETCH_BYTES),
                &[KeyValue::new("direction", "download")],
            );
            observer.observe(
                observe(&REMOTE_PUT_BYTES),
                &[KeyValue::new("direction", "upload")],
            );
        })
        .build();

    meter
        .u64_observable_counter(provider.scope_name("transfer.fragments"))
        .with_description("Fragments transferred to and from a remote")
        .with_callback(|observer| {
            observer.observe(
                observe(&REMOTE_FETCH_FRAGMENTS),
                &[KeyValue::new("direction", "download")],
            );
            observer.observe(
                observe(&REMOTE_PUT_FRAGMENTS),
                &[KeyValue::new("direction", "upload")],
            );
        })
        .build();
}
