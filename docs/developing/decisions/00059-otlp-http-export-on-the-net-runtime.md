---
status: accepted
date: 2026-12-02
---

# ADR-00059: OTLP/HTTP export runs on the net runtime through Lore's own HTTP client

## Context and Problem Statement

`loreserver` exported logs, metrics and traces over OTLP/gRPC only. Backends and gateways that accept only OTLP/HTTP needed a collector in front of them. [Tasks](../code-standards/tasks.md) requires every telemetry exporter to run its connections and DNS lookups on the net runtime, not on the core blocking pool, as a tonic channel does when it is built on net.

The OpenTelemetry SDK exported from threads of its own: the batch span and log processors and the metric periodic reader each ran on a `std::thread` and drove the export under `futures_executor::block_on`. No Tokio runtime was current on those threads. The SDK's async HTTP clients (`reqwest-client`, `hyper-client`) needed one and failed there. Its default client, `reqwest-blocking-client`, built one `reqwest::blocking::Client` per exporter, each with a hidden thread and runtime outside Lore's fixed pools. The SDK also applied the exporter's timeout only to the clients it built itself.

How should the HTTP exporters send their requests?

## Decision Drivers

- Network clients are built on and run on the net runtime.
- Resources are known and bounded ([engineering principles](../code-standards/engineering-principles.md) §4).
- The gRPC path stays as it is, and the same pool-held test covers both protocols.

## Considered Options

- The SDK's `reqwest-blocking-client`.
- The SDK's `reqwest-client` or `hyper-client`.
- The SDK's experimental `*_with_async_runtime` processors.
- A Lore `HttpClient` that spawns each request on the net runtime.

## Decision Outcome

Chosen option: "a Lore `HttpClient` that spawns each request on the net runtime" (`NetHttpClient`). `send_bytes` runs on the SDK's export thread, spawns the request on net and awaits its handle, so connections, DNS lookups and the timeout run there. It runs the spawned request future with telemetry suppressed, which a spawned task would otherwise lose, so that future's own log events don't feed the next batch. The connection tasks the client spawns run outside that context, as tonic's do. It reuses `opentelemetry-http`'s `HttpClient` implementation for `reqwest::Client`, and sets the timeout on the reqwest client itself. The client follows no redirects, as tonic doesn't.

The other options are rejected. The blocking client adds three hidden threads and runtimes outside Lore's pools. The async clients fail on threads without a Tokio runtime. The experimental processors change all three processors for both protocols and need runtime wiring of their own.

Lore enables the SDK's `http-proto` feature and no client feature, so a missed `with_http_client` call fails at startup. Each exporter builds its own client, one connection pool per signal, as it has one tonic channel per signal. The setting is `[telemetry.exporter] protocol`, `grpc` by default or `http/protobuf`, and the endpoint is a base URL to which Lore appends `/v1/<signal>`, because the SDK adds no path to an endpoint set in code.

### Consequences

- Good, because HTTP export runs where gRPC export runs, with no extra threads.
- Good, because later telemetry that exports over HTTP, such as client telemetry, can reuse this client once it moves out of `lore-server`.
- Bad, because Lore owns a small client the SDK would otherwise provide, and must keep it in step with the SDK's `HttpClient` trait.
- Neutral, because `http/json` is not supported.
