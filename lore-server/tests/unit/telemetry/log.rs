// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_server::telemetry::log::*;
use lore_telemetry::ExporterProtocol;
use opentelemetry_sdk::logs::LogBatch;
use opentelemetry_sdk::logs::LogExporter as _;

use crate::telemetry::assert_connects_while_the_core_blocking_pool_is_held;
use crate::telemetry::assert_http_export_posts_to;

mod log_exporter {
    use super::*;

    /// The log exporter reaches a collector named by hostname while every core blocking thread is
    /// held.
    #[test]
    fn connects_by_hostname_while_the_core_blocking_pool_is_held() {
        for protocol in [ExporterProtocol::Grpc, ExporterProtocol::HttpProtobuf] {
            assert_connects_while_the_core_blocking_pool_is_held(protocol, |config| {
                let exporter = log_exporter(config).expect("building the exporter");
                Box::new(move || {
                    let _ = futures::executor::block_on(exporter.export(LogBatch::new(&[])));
                })
            });
        }
    }

    /// The log exporter posts to `/v1/logs` of the base endpoint.
    #[test]
    fn http_export_posts_to_the_signal_path() {
        assert_http_export_posts_to("/v1/logs", |config| {
            let exporter = log_exporter(config).expect("building the exporter");
            Box::new(move || {
                futures::executor::block_on(exporter.export(LogBatch::new(&[])))
                    .expect("the export succeeds");
            })
        });
    }
}
