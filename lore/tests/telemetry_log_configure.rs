// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Configuring logging after telemetry keeps the level telemetry exports.
//!
//! In a process of its own: `init` runs once per process, and the log level it sets is
//! process-wide.

use lore::log::LoreLogConfig;
use lore::telemetry::Process;
use lore_base::log::LoreLogLevel;
use lore_telemetry::ClientTelemetryConfig;

#[test]
fn configure_after_telemetry_keeps_the_exported_level() {
    let config: ClientTelemetryConfig = toml::from_str(
        "[exporter]\nendpoint = \"http://127.0.0.1:9\"\nprotocol = \"http/protobuf\"\n\
         queue_size = 16\ntimeout = 1000\n[logs]\nlevel = \"trace\"\n",
    )
    .expect("the configuration parses");
    lore::telemetry::init(&config, Process::Cli).expect("telemetry is set up");
    assert_eq!(lore_base::log::log_level(), LoreLogLevel::Trace);

    assert_eq!(lore::log::configure(&LoreLogConfig::default()), 0);
    assert_eq!(
        lore_base::log::log_level(),
        LoreLogLevel::Trace,
        "trace lines still reach the callback"
    );
}
