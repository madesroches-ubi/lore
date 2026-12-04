// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::time::Duration;

use bytes::Bytes;
use http::Request;
use lore_telemetry::ClientExporterConfig;
use lore_telemetry::ExporterConfig;
use lore_telemetry::ExporterProtocol;
use lore_telemetry::export::*;
use opentelemetry_http::HttpClient as _;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;

#[test]
fn a_signal_endpoint_appends_the_signal_path() {
    assert_eq!(
        signal_endpoint("http://c:4318", "/v1/traces"),
        "http://c:4318/v1/traces"
    );
}

#[test]
fn a_signal_endpoint_drops_a_trailing_slash() {
    assert_eq!(
        signal_endpoint("http://c:4318/", "/v1/traces"),
        "http://c:4318/v1/traces"
    );
}

#[test]
fn a_signal_endpoint_keeps_a_path_prefix() {
    assert_eq!(
        signal_endpoint("https://gw/otlp", "/v1/traces"),
        "https://gw/otlp/v1/traces"
    );
}

mod net_http_client {
    use super::*;

    /// A collector that accepts a connection and never answers fails the request at the client's
    /// timeout, not never.
    #[test]
    fn a_request_times_out() {
        lore_base::runtime::core_runtime().block_on(async {
            let collector = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binding the collector");
            let port = collector
                .local_addr()
                .expect("the collector's address")
                .port();
            let client =
                NetHttpClient::new(Duration::from_millis(200)).expect("building the client");
            let request = Request::post(format!("http://127.0.0.1:{port}/v1/traces"))
                .body(Bytes::new())
                .expect("building the request");

            let (_accepted, result) = tokio::join!(
                collector.accept(),
                tokio::time::timeout(Duration::from_secs(5), client.send_bytes(request)),
            );
            let error = result
                .expect("the request fails at the client's timeout")
                .expect_err("an unanswered request fails");
            assert!(
                error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout),
                "the request fails with a timeout, not {error}"
            );
        });
    }

    /// A collector that answers with a redirect has its answer returned, not followed: a followed
    /// redirect would resend the export, with its headers, to the host the `Location` names.
    #[test]
    fn a_redirect_is_not_followed() {
        lore_base::runtime::core_runtime().block_on(async {
            let collector = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binding the collector");
            let port = collector
                .local_addr()
                .expect("the collector's address")
                .port();
            let client = NetHttpClient::new(Duration::from_secs(5)).expect("building the client");
            let request = Request::post(format!("http://127.0.0.1:{port}/v1/traces"))
                .body(Bytes::from_static(b"export"))
                .expect("building the request");
            let answer = async {
                let (mut socket, _) = collector.accept().await.expect("accepting the export");
                let mut buffer = [0u8; 1024];
                let _ = socket.read(&mut buffer).await.expect("reading the export");
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/elsewhere\r\n\
                             Content-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("answering with a redirect");
            };

            let ((), result) = tokio::join!(
                answer,
                tokio::time::timeout(Duration::from_secs(5), client.send_bytes(request)),
            );
            let response = result
                .expect("the request completes")
                .expect("the redirect is returned as the response");
            assert_eq!(response.status(), http::StatusCode::FOUND);
        });
    }
}

/// What a collector read of the one request it served.
struct ServedRequest {
    path: String,
    headers: Vec<(String, String)>,
}

/// Serves one request on `collector`, answering `200 OK` with an empty body.
async fn serve_one_request(collector: &TcpListener) -> ServedRequest {
    let (mut stream, _) = collector.accept().await.expect("accepting the export");
    let mut head = Vec::new();
    let mut chunk = [0u8; 4096];
    let body_start = loop {
        let read = stream.read(&mut chunk).await.expect("reading the request");
        assert_ne!(read, 0, "the request ends before its head does");
        head.extend_from_slice(&chunk[..read]);
        if let Some(end) = head.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let text = String::from_utf8_lossy(&head[..body_start]).into_owned();
    let mut lines = text.lines();
    let path = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .unwrap_or_default()
        .to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut remaining = length.saturating_sub(head.len() - body_start);
    while remaining > 0 {
        let read = stream.read(&mut chunk).await.expect("reading the body");
        assert_ne!(read, 0, "the request ends before its body does");
        remaining = remaining.saturating_sub(read);
    }
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        .await
        .expect("answering the export");
    ServedRequest { path, headers }
}

fn http_exporter_config(port: u16, headers: &[(&str, &str)]) -> ClientExporterConfig {
    ClientExporterConfig {
        exporter: ExporterConfig {
            endpoint: format!("http://127.0.0.1:{port}"),
            queue_size: 1,
            timeout: 10_000,
            protocol: ExporterProtocol::HttpProtobuf,
        },
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    }
}

/// An HTTP export posts to its signal's path under the endpoint, carrying the configured headers.
#[test]
fn each_http_exporter_posts_to_its_path_with_the_configured_headers() {
    lore_base::runtime::core_runtime().block_on(async {
        for (path, export) in [
            ("/v1/traces", Box::new(export_spans) as Export),
            ("/v1/logs", Box::new(export_logs) as Export),
        ] {
            let collector = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binding the collector");
            let port = collector.local_addr().expect("the address").port();
            let config = http_exporter_config(port, &[("x-ingest-key", "secret")]);
            let sender = std::thread::spawn(move || export(config));
            let served =
                tokio::time::timeout(Duration::from_secs(10), serve_one_request(&collector))
                    .await
                    .expect("the exporter posts a request");
            sender.join().expect("the export succeeds");
            assert_eq!(served.path, path);
            assert!(
                served
                    .headers
                    .contains(&("x-ingest-key".to_owned(), "secret".to_owned())),
                "the configured header is sent: {:?}",
                served.headers
            );
        }
    });
}

type Export = Box<dyn FnOnce(ClientExporterConfig) + Send>;

fn export_spans(config: ClientExporterConfig) {
    use opentelemetry_sdk::trace::SpanExporter as _;
    let exporter = span_exporter(&config).expect("building the exporter");
    futures::executor::block_on(exporter.export(Vec::new())).expect("the export succeeds");
}

fn export_logs(config: ClientExporterConfig) {
    use opentelemetry_sdk::logs::LogBatch;
    use opentelemetry_sdk::logs::LogExporter as _;
    let exporter = log_exporter(&config).expect("building the exporter");
    futures::executor::block_on(exporter.export(LogBatch::new(&[]))).expect("the export succeeds");
}

/// A header the gRPC metadata can't carry fails the build of the exporter rather than being
/// dropped.
#[test]
fn a_header_grpc_cannot_carry_is_an_error() {
    let mut config = http_exporter_config(4317, &[("not a header name", "value")]);
    config.exporter.protocol = ExporterProtocol::Grpc;
    assert!(span_exporter(&config).is_err());
}
