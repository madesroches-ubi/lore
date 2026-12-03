// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_telemetry::ExporterConfig;
use lore_telemetry::ExporterProtocol;

fn exporter(protocol: Option<&str>) -> Result<ExporterConfig, toml::de::Error> {
    let protocol = protocol.map_or_default(|protocol| format!("protocol = \"{protocol}\"\n"));
    toml::from_str(&format!(
        "endpoint = \"http://collector:4318\"\nqueue_size = 2048\ntimeout = 10000\n{protocol}"
    ))
}

mod exporter_protocol {
    use super::*;

    /// A configuration written before the setting existed keeps exporting over gRPC.
    #[test]
    fn defaults_to_grpc() {
        assert_eq!(exporter(None).unwrap().protocol, ExporterProtocol::Grpc);
    }

    #[test]
    fn parses_each_supported_protocol() {
        assert_eq!(
            exporter(Some("grpc")).unwrap().protocol,
            ExporterProtocol::Grpc
        );
        assert_eq!(
            exporter(Some("http/protobuf")).unwrap().protocol,
            ExporterProtocol::HttpProtobuf
        );
    }

    #[test]
    fn rejects_a_protocol_it_does_not_export_over() {
        assert!(exporter(Some("http/json")).is_err());
        assert!(exporter(Some("http")).is_err());
    }
}
