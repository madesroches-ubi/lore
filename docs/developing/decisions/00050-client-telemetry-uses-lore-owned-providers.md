---
status: accepted
date: 2026-12-04
---

# ADR-00050: Client telemetry uses providers Lore owns, with the trace context in the call arguments

## Context and Problem Statement

The `lore` command, the service and hosts of the C API exported nothing. They run for seconds, often as short-lived processes, may relay a call to a service in another process, and may be embedded in a host that has its own telemetry. How should they export traces, metrics and logs, and join the trace of a relayed call?

This extends [ADR-00012](00012-log-dispatch.md) and [ADR-00049](00049-otlp-http-export-on-the-net-runtime.md), and supersedes neither.

## Decision Drivers

- A library inside a host process must not take over the host's global providers or logging.
- Short-lived processes must flush on exit without a dead collector holding them.
- Idle cost is zero when nothing is configured.
- A relayed call has to continue the trace of its caller on a transport with no room for headers.

## Considered Options

- Install global OpenTelemetry providers and a `tracing` subscriber.
- Providers owned by `lore-telemetry` in slots that only Lore code reads.
- No span context, only separate traces per process.

## Decision Outcome

Chosen option: "providers owned by `lore-telemetry`". Tracer, logger and meter providers sit in process-wide slots filled by `lore::telemetry::init` or `lore_telemetry_configure`. Nothing is set globally and no `tracing` subscriber is installed. Lore log events reach the logger provider through the existing log dispatch. One operation span per command is started where the command is dispatched, local or relayed. The span context travels in `LoreGlobalArgs` as W3C `traceparent` and `tracestate` text, and in the `ExecutionContext`, so the service continues it. Exporters reuse `NetHttpClient`, moved to `lore-telemetry`, and tonic on the net runtime. Metrics use delta temporality over observable counters on process atomics. Shutdown flushes the three providers on helper threads under one deadline, `shutdown_timeout`.

### Consequences

- Good, because a host's own providers and logging are untouched.
- Good, because a process with no `[telemetry]` pays one relaxed load per call site.
- Good, because a relayed call is one trace across processes.
- Bad, because `LoreGlobalArgs` grows by 32 bytes, which changes the protocol schema hash: a running service must be restarted after an upgrade, and C hosts must recompile.
- Bad, because a collector that is down costs up to `shutdown_timeout` at exit.
