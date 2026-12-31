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
| Kafka auto-commit (`enable.auto.commit=true`) | Explicit `XACK` after `process_event` succeeds |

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

The migration itself left `sheets::process_event` alone; it has since been
changed to report failures (see below).

## Consumer semantics

- **Group:** `sheet_worker_group`, consumer `sheet-worker`.
- **Start position:** the group is created at `"0"` (matches the old
  `auto.offset.reset=earliest`).
- **Loop:** one entry at a time, in order. Each iteration first reads pending
  entries (id `"0"`, non-blocking) and only blocks on new entries (id `">"`,
  5 s) when nothing is pending. With nothing pending, Redis answers id `"0"`
  with the stream and an *empty list*, not with an empty reply. The first
  version missed that and never read a new entry.
- **Delivery:** at-least-once. What happens to an entry:

  | Result | Action |
  |---|---|
  | Done (also: row to change not found, unknown event type) | delete the cache key, `XACK` |
  | Temporary failure: network, token, timeout, any error answer to a read (a missing tab too), any error answer except 400 to a write | no `XACK`; same entry again after 2 s, doubling to 60 s, for as long as it takes |
  | Can never work: no `data`, bad JSON, write answered with 400 | copy to `quest.events.failed`, then `XACK` |

- **No double rows:** before appending, the worker looks for the row (quest ID;
  quest + user; quest + user + proof URL; community name), so an entry can be
  handled again safely. (Not covered: a write that Google finishes only after
  the worker has given up and looked again.) `TAKE_QUEST` never changes the
  status of a row that is already there, `RETAKE_QUEST` only a `DROPPED` one,
  `SUBMIT_PROOF` never a `VERIFIED` one.
- **Deadline check:** every 10 minutes, but only when no entry is waiting.
- **Cells:** rows are appended with `RAW`: text is never run as a formula. The
  time in a row is when the event was published (from the entry ID).
- **Redis errors:** the worker logs, waits 5 s and exits with code 1. Compose
  restarts it, and start-up creates the group again if it is gone. Run as a
  native binary, it needs a supervisor that does the same (systemd:
  `Restart=always`), or it stays down after a Redis restart.

### Failed entries

`quest.events.failed` holds `id` (the original entry), `error` and `data`.

```bash
docker compose exec redis redis-cli --raw XRANGE quest.events.failed - +
# try one again (it gets a new time and goes to the end of the queue); <id> is the first line of the entry:
docker compose exec -T redis redis-cli --raw XRANGE quest.events.failed <id> <id> | tail -n 1 \
  | docker compose exec -T redis redis-cli -x XADD quest.events '*' data
```

Look at the sheet before trying one again: an old `EDIT_QUEST` or `DROP_QUEST`
overwrites whatever changed since, a `VERIFIED` status too.

### Looking at the backlog, and skipping it

`XACK` does not remove entries, so `XLEN` is not the backlog.

```bash
docker compose exec redis redis-cli XINFO GROUPS quest.events   # lag = not read yet (can be empty after SETID), pending = being tried
docker compose exec redis redis-cli XPENDING quest.events sheet_worker_group - + 10
docker compose exec redis redis-cli XRANGE quest.events '(<last-delivered-id>' + COUNT 20
```

The worker replays the backlog as soon as it starts. To look first, or to skip
it, do that while it is stopped:

```bash
docker compose stop sheet-worker
# look, with the commands above; then, only to skip everything:
docker compose exec redis redis-cli XGROUP SETID quest.events sheet_worker_group '$'
docker compose exec redis redis-cli XACK quest.events sheet_worker_group <id>   # each ID from XPENDING
docker compose up -d --build sheet-worker
```

An ID instead of `$` skips only up to and including that entry. A single stuck
entry can be skipped with the `XACK` line alone, while the worker runs.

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
   removed manually if upgrading in place. CI no longer publishes images, so
   build the services here (`docker compose up -d --build`) to get newer code.
   Before the first start of a worker that can read new entries, see
   "Looking at the backlog" above: everything since the migration is replayed.
2. The Redis instance must have persistence enabled (compose already runs
   `--appendonly yes`), otherwise the event bus loses queued entries on
   restart. Set `dir`/`appendonly` on whatever Redis the bots point at.
3. Verify after deploy:
   ```bash
   docker compose exec redis redis-cli XINFO GROUPS quest.events
   # expect: sheet_worker_group with pending=0 and lag=0 after a test event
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
