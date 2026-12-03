// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::Request;
use http::Response;
use lore_error_set::prelude::*;
use lore_telemetry::TelemetryError;
use opentelemetry::Context;
use opentelemetry::context::FutureExt;
use opentelemetry_http::HttpClient;
use opentelemetry_http::HttpError;

/// An OTLP/HTTP client whose requests run on the net runtime.
///
/// The SDK exports from threads of its own, under `block_on`, where no Tokio runtime is current.
/// Each request is spawned on net and its handle awaited, so connections, DNS lookups and the
/// timeout run there, as a tonic channel's do.
#[derive(Clone, Debug)]
pub struct NetHttpClient(reqwest::Client);

impl NetHttpClient {
    /// Builds a client that fails a request after `timeout` and follows no redirects. The SDK
    /// applies its own timeout only to the clients it builds itself. A followed redirect would
    /// resend the export, or a body-less `GET` for 301 to 303, with the exporter's headers, to the
    /// host the `Location` names.
    ///
    /// Builds the net runtime, as building a gRPC exporter does, so its size is fixed from then
    /// on.
    pub fn new(timeout: Duration) -> Result<Self, TelemetryError> {
        lore_base::runtime::net_runtime();
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .tls_built_in_webpki_certs(true)
            .tls_built_in_native_certs(true)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .internal("Failed to build OTLP HTTP client")?;
        Ok(Self(client))
    }
}

#[async_trait]
impl HttpClient for NetHttpClient {
    /// A spawned task doesn't inherit the caller's OpenTelemetry context, so the request future
    /// is given a context with telemetry suppressed, and its own log events don't feed the next
    /// batch. The connection tasks the client spawns run outside that context.
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let client = self.0.clone();
        let context = Context::current().with_telemetry_suppressed();
        let send = async move { client.send_bytes(request).await }.with_context(context);
        lore_base::lore_spawn_net_nocontext!(send).await?
    }
}
