// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_base::log::LoreLogLevel;
use lore_telemetry::ClientTelemetryConfig;
use lore_telemetry::ExporterProtocol;

const EXPORTER: &str =
    "[exporter]\nendpoint = \"http://collector:4318\"\nqueue_size = 2048\ntimeout = 10000\n";

fn parse(text: &str) -> Result<ClientTelemetryConfig, toml::de::Error> {
    toml::from_str(text)
}

#[test]
fn a_full_table_parses() {
    let config = parse(
        "additional_labels = { team = \"build\" }\nshutdown_timeout = 500\n\
         [exporter]\nendpoint = \"https://otlp.example.com\"\nprotocol = \"http/protobuf\"\n\
         queue_size = 512\ntimeout = 3000\n[exporter.headers]\nx-ingest-key = \"secret\"\n\
         [traces]\nsample_rate = 0.25\n[metrics]\nexport_interval_millis = 1000\n\
         [logs]\nenabled = false\nlevel = \"warn\"\n",
    )
    .expect("the table parses");
    assert_eq!(
        config.exporter.exporter.endpoint,
        "https://otlp.example.com"
    );
    assert_eq!(
        config.exporter.exporter.protocol,
        ExporterProtocol::HttpProtobuf
    );
    assert_eq!(config.exporter.exporter.queue_size, 512);
    assert_eq!(config.exporter.exporter.timeout, 3000);
    assert_eq!(config.exporter.headers["x-ingest-key"], "secret");
    assert_eq!(config.traces.sample_rate, 0.25);
    assert_eq!(config.metrics.export_interval_millis, 1000);
    assert!(!config.logs.enabled);
    assert_eq!(config.logs.level, LoreLogLevel::Warn);
    assert_eq!(config.additional_labels["team"], "build");
    assert_eq!(config.shutdown_timeout, 500);
}

#[test]
fn defaults_apply_to_what_the_table_leaves_out() {
    let config = parse(EXPORTER).expect("the table parses");
    assert_eq!(config.traces.sample_rate, 1.0);
    assert_eq!(config.metrics.export_interval_millis, 30000);
    assert!(config.logs.enabled);
    assert_eq!(config.logs.level, LoreLogLevel::Info);
    assert_eq!(config.shutdown_timeout, 2000);
    assert_eq!(config.exporter.exporter.protocol, ExporterProtocol::Grpc);
    assert!(config.exporter.headers.is_empty());
    assert!(config.additional_labels.is_empty());
}

#[test]
fn an_exporter_is_required() {
    assert!(parse("[traces]\nsample_rate = 0.5\n").is_err());
}

#[test]
fn the_exporter_needs_an_endpoint_a_queue_size_and_a_timeout() {
    for missing in ["endpoint", "queue_size", "timeout"] {
        let exporter: String = EXPORTER
            .lines()
            .filter(|line| !line.starts_with(missing))
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(parse(&exporter).is_err(), "{missing} must be required");
    }
}

#[test]
fn an_unknown_key_is_an_error_beside_the_exporter() {
    for table in [
        "[traces]\nsample-rate = 0.5\n",
        "[metrics]\ninterval = 5\n",
        "[logs]\nlevell = \"info\"\n",
    ] {
        assert!(
            parse(&format!("{EXPORTER}{table}")).is_err(),
            "{table:?} must not parse"
        );
    }
    assert!(parse(&format!("typo = 1\n{EXPORTER}")).is_err());
}

#[test]
fn the_log_level_names_a_level_and_never_none() {
    for level in ["trace", "debug", "info", "warn", "error"] {
        assert!(
            parse(&format!("{EXPORTER}[logs]\nlevel = \"{level}\"\n")).is_ok(),
            "{level}"
        );
    }
    for level in ["none", "verbose", "Info"] {
        assert!(
            parse(&format!("{EXPORTER}[logs]\nlevel = \"{level}\"\n")).is_err(),
            "{level}"
        );
    }
}

#[test]
fn the_sample_rate_is_a_fraction() {
    for rate in ["0.0", "1.0", "0.05"] {
        assert!(parse(&format!("{EXPORTER}[traces]\nsample_rate = {rate}\n")).is_ok());
    }
    for rate in ["-0.1", "1.5"] {
        assert!(parse(&format!("{EXPORTER}[traces]\nsample_rate = {rate}\n")).is_err());
    }
}

#[test]
fn the_export_interval_is_not_zero() {
    assert!(
        parse(&format!(
            "{EXPORTER}[metrics]\nexport_interval_millis = 0\n"
        ))
        .is_err()
    );
}
