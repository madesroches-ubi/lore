---
type: feature
---

- `lore`: a `[telemetry]` table in the user-level `config.toml` makes the `lore` command and the
  service export traces, metrics and logs over OTLP, over gRPC or HTTP. Each command is one trace
  with spans for fragment downloads and uploads that report the count and the sum, shortest and
  longest of their round trips, and a command relayed to the service continues the caller's trace.
  Without the table nothing is exported. A table that doesn't parse turns telemetry off with a
  warning and the command runs. See the CLI configuration reference.
- `lore-capi`: `lore_telemetry_configure` starts the same export in a host process from TOML text.
  Once telemetry is configured, a host that registered a log callback also receives
  `LORE_EVENT_LOG` for events at the exported level.
