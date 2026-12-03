// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::time::Duration;

use bytes::Bytes;
use http::Request;
use lore_server::telemetry::http_client::*;
use opentelemetry_http::HttpClient as _;
use tokio::net::TcpListener;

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
}
