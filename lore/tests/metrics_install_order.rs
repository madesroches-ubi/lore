// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! An instrument created after `init` is exported, as the providers are installed before the
//! first instrument is created.
//!
//! In a process of its own: `init` runs once per process.

mod telemetry_support;

use std::time::Duration;
use std::time::Instant;

use lore::telemetry::Process;
use lore_telemetry::ClientTelemetryConfig;
use lore_telemetry::InstrumentProvider;
use telemetry_support::Answer;
use telemetry_support::Collector;

struct Probe;

impl InstrumentProvider for Probe {
    fn namespace(&self) -> &'static str {
        "lore.install_order_probe"
    }
}

#[test]
fn an_instrument_created_after_init_is_exported() {
    let collector = Collector::start(Answer::Ok);
    let config: ClientTelemetryConfig = toml::from_str(&format!(
        "[exporter]\nendpoint = \"{}\"\nprotocol = \"http/protobuf\"\nqueue_size = 16\n\
         timeout = 2000\n[metrics]\nexport_interval_millis = 100\n",
        collector.endpoint()
    ))
    .expect("the configuration parses");
    lore::telemetry::init(&config, Process::Cli).expect("telemetry is set up");

    let probe = Probe;
    probe.counter("created_after_init").add(3, &[]);

    let needle = b"lore.install_order_probe.created_after_init";
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let exported = collector.requests().iter().any(|request| {
            request.path == "/v1/metrics"
                && request
                    .body
                    .windows(needle.len())
                    .any(|window| window == needle)
        });
        if exported {
            break;
        }
        assert!(Instant::now() < deadline, "the instrument was not exported");
        std::thread::sleep(Duration::from_millis(50));
    }
}
