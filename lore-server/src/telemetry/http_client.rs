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
    /// Builds a client that fails a request after `timeout`. The SDK applies its own timeout only
    /// to the clients it builds itself.
    pub fn new(timeout: Duration) -> Result<Self, TelemetryError> {
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .tls_built_in_webpki_certs(true)
            .tls_built_in_native_certs(true)
            .timeout(timeout)
            .build()
            .internal("Failed to build OTLP HTTP client")?;
        Ok(Self(client))
    }
}

#[async_trait]
impl HttpClient for NetHttpClient {
    /// The spawned request carries the SDK thread's telemetry suppression, which a spawned task
    /// would otherwise lose, so the client's own log events don't feed the next batch.
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let client = self.0.clone();
        let context = Context::current().with_telemetry_suppressed();
        let send = async move { client.send_bytes(request).await }.with_context(context);
        lore_base::lore_spawn_net_nocontext!(send).await?
    }
}
