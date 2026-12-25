# rule-engine-service-rs

The Rust port of [rule-engine-service](../README.md): the same routes, configuration, Redis keys and stored bytes, so
either image can serve the same Redis, together or one after the other. The .NET service stays the reference.

```bash
docker run --rm -p 8080:8080 -e ConnectionStrings__Redis=host.docker.internal:6379 bklooste/rule-engine-service-rs
```

Events are never deserialised into models or a node tree. `src/json.rs` indexes the request's own bytes, as
`JsonDocument` does; conditions read from that index, and the answer is written from references into the compiled
fragments and the request.

## Develop

No toolchain is needed, only Docker.

```bash
./build.sh cargo test
./parity/run.sh            # the same calls through the .NET and Rust images: answers and Redis data must be equal
SEED=7 ROUNDS=600 ./parity/run.sh
```

A behaviour change goes into both implementations. `src/openapi.json` is the .NET service's document, captured from a
run without AOT (`dotnet run -p:PublishAot=false`) with `servers` replaced by `"__SERVERS__"`; capture it again when
the API changes. `parity/load.py <url>` measures throughput.

## Differences from the .NET service

- `GET /openapi/v1.json` answers; in the published .NET image it returns 500.
- The explain endpoint quotes event values as sent, and words a few errors about malformed rules differently.
- A date compared with `ago()` must be ISO 8601, `yyyy/MM/dd` or `MM/dd/yyyy`; .NET accepts more forms.
- `appsettings.json` must be plain JSON, without comments. Settings are not read from the command line.
- Redis connection strings: one host, with `password`, `user`, `defaultDatabase`, `ssl` and `abortConnect`; other
  options are ignored.
- Telemetry exports server traces and request durations, not a span per Redis command.

## Measured

Published images limited to 4 CPUs, 16 connections, one machine (WSL2), `parity/load.py`:

| Request | .NET (AOT) | Rust |
|---|---|---|
| 100 deep events (692 KB), 10 rules | 144 req/s, p99 216 ms | 741 req/s, p99 49 ms |
| 100 deep events, 100 rules | 131 req/s, p99 266 ms | 426 req/s, p99 73 ms |
| 1 deep event (6 KB), 10 rules | 4,132 req/s, p99 13 ms | 7,822 req/s, p99 8 ms |
| Memory after the run | 158 MiB | 25 MiB |
| Image | 56 MB | 43 MB |
