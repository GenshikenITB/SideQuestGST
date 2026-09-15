# Migration: Kafka → Redis Streams

This document describes the swap of the Apache Kafka broker for a Redis Stream
as the inter-service event bus. The change was made to fit the whole stack
(WordPress + MariaDB + both bots) inside 2 GB of RAM on an ARM single-board
computer (HG680P), where a 512 MB-heap Kafka JVM was the single largest
consumer.

## What changed

| Before | After |
|---|---|
| `apache/kafka:latest` container (KRaft, `-Xmx512M`) | `redis:7-alpine` container (already present, now also the bus) |
| `bot-gateway` producer via `rdkafka::FutureProducer` | `XADD quest.events * data <json>` via the `redis` crate |
| `sheet-worker` consumer via `rdkafka::StreamConsumer` | `XREADGROUP` on group `sheet_worker_group` + `XACK` after processing |
| Kafka auto-commit (`enable.auto.commit=true`) | Explicit `XACK` after `process_event` completes |

**Dependency impact:** `rdkafka` (and its librdkafka C dependency, plus
`cmake`/`libsasl2-dev`/`libssl-dev` in the build images) is gone from both
crates and from `Cargo.lock`. The `redis` crate gained the `streams` feature.
This also makes plain `cargo build --target aarch64-unknown-linux-gnu` viable
for cross-compiling the bots to ARM.

## Wire format (unchanged)

A stream entry carries one field, `data`, whose value is the same JSON
`EventMessage` envelope the Kafka payload used:

```json
{"event_type": "CREATE_QUEST", "payload": "{...}"}
```

`sheets::process_event` and the existing tests are untouched.

## Consumer semantics

- **Group:** `sheet_worker_group`, consumer `sheet-worker`.
- **Start position:** the group is created at `"0"` (matches the old
  `auto.offset.reset=earliest`).
- **Loop:** each iteration first reads pending entries (id `"0"`, non-blocking)
  for crash recovery, and only blocks on new entries (id `">"`, 5 s) when
  nothing is pending.
- **Delivery:** `XACK` happens *after* `process_event`. If the worker dies
  mid-processing, the entry stays in the pending list and is redelivered on the
  next start — at-least-once, fixing the window where Kafka's async auto-commit
  could drop an in-flight event.

## Behaviour fix (web submissions)

`POST /api/submit` previously published the **raw** `WebsiteQuestSubmission`
JSON. The sheet worker deserialises `EventMessage`, so those payloads failed
parsing and every web submission was silently dropped. The handler now wraps
the payload in `EventMessage { event_type: "WEB_SUBMISSION", payload }`.

## Environment variables

| Removed | Replacement |
|---|---|
| `KAFKA_BROKERS` | `REDIS_URL` (already existed for the cache) |
| `KAFKA_EXTERNAL_PORT` | `REDIS_EXTERNAL_PORT` |

Stream/group/consumer names are constants in `sheet-worker/src/main.rs`
(`STREAM_KEY`, `GROUP`, `CONSUMER`) and `bot-gateway/src/events.rs`
(`QUEST_EVENTS`). The stream key stays `quest.events` to match existing docs.

## Deploying

1. `docker compose pull && docker compose up -d` — the kafka service is no
   longer defined; the old `gst-kafka` container and `kafka_data` volume can be
   removed manually if upgrading in place.
2. The Redis instance must have persistence enabled (compose already runs
   `--appendonly yes`), otherwise the event bus loses queued entries on
   restart. Set `dir`/`appendonly` on whatever Redis the bots point at.
3. Verify after deploy:
   ```bash
   docker compose exec redis redis-cli XINFO GROUPS quest.events
   # expect: sheet_worker_group with pending=0 after a test event
   ```

## ARM note

With librdkafka gone, the bots are pure Rust and cross-compile without a
sysroot — `cargo check --target aarch64-unknown-linux-gnu` passes for the whole
workspace with nothing but a target C compiler for `ring`.

**Interpreter caveat (verified):** the nix cross-gcc produces binaries whose
`.interp` points into the nix store (`/nix/store/…/ld-linux-aarch64.so.1`),
which does not exist on Armbian. For deployable binaries use one of:

- `cargo-zigbuild`: `cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.31`
  (emits a standard `/lib/ld-linux-aarch64.so.1` interpreter), or
- fully static musl: `--target aarch64-unknown-linux-musl` (no interpreter at
  all), or
- `patchelf --set-interpreter /lib/ld-linux-aarch64.so.1` on the nix-built
  binary as a one-off fixup.
