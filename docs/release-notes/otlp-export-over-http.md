---
type: feature
---

- `lore-server`: `[telemetry.exporter] protocol = "http/protobuf"` exports logs, metrics and
  traces over OTLP/HTTP, for backends and gateways that accept only OTLP/HTTP. The endpoint is the
  base URL, such as `http://collector:4318`, and the server appends `/v1/logs`, `/v1/metrics` and
  `/v1/traces`. `protocol` defaults to `grpc`, so existing configurations export as before. The Helm
  chart takes it as `telemetry.exporter.protocol`.
