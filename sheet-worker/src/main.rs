mod models;
mod sheets;

use google_sheets4::chrono::{DateTime, Utc};
use google_sheets4::{hyper, hyper_rustls, oauth2, Sheets};
use redis::streams::{StreamId, StreamReadOptions, StreamReadReply};
use redis::{AsyncCommands, AsyncConnectionConfig};
use std::env;
use std::future::Future;
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};

use crate::models::EventMessage;
use crate::sheets::{EventError, HubType};

/// Redis Stream key carrying quest events from the bot (formerly the
/// `quest.events` Kafka topic) plus its consumer-group identity.
const STREAM_KEY: &str = "quest.events";
const GROUP: &str = "sheet_worker_group";
const CONSUMER: &str = "sheet-worker";

/// Entries that can never be handled are copied here before they are acknowledged.
const FAILED_KEY: &str = "quest.events.failed";

/// How long (ms) XREADGROUP blocks for new entries before looping. A finite
/// block keeps the connection warm and surfaces drops; `0` would block forever.
const BLOCK_MS: usize = 5_000;

/// Longest wait for an answer from Redis; must be longer than `BLOCK_MS`.
const REDIS_TIMEOUT: Duration = Duration::from_secs(30);

/// Pause before exiting on a Redis error, so that restarts do not follow each other at once.
const EXIT_DELAY: Duration = Duration::from_secs(5);

/// Pause after a temporary failure: doubled each time, back to the first value after a success.
const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);

const EVENT_TIMEOUT: Duration = Duration::from_secs(120);
const DEADLINE_CHECK_TIMEOUT: Duration = Duration::from_secs(300);
const DEADLINE_CHECK_INTERVAL: Duration = Duration::from_secs(600);

#[tokio::main]
async fn main() {
    dotenv::dotenv().ok();

    let redis_url = env::var("REDIS_URL").expect("missing REDIS_URL");
    let redis_client = redis::Client::open(redis_url).expect("Invalid Redis URL");

    let sa_key_path = env::var("GOOGLE_APPLICATION_CREDENTIALS").unwrap_or("/app/credentials.json".to_string());
    let sheet_id = env::var("GOOGLE_SHEET_ID").expect("Missing GOOGLE_SHEET_ID");

    println!("Starting Sheet Worker...");
    println!("Auth Key Path: {}", sa_key_path);

    let secret = oauth2::read_service_account_key(&sa_key_path)
        .await
        .expect("Failed to read credentials.json");

    let auth = oauth2::ServiceAccountAuthenticator::builder(secret)
        .build()
        .await
        .expect("Failed to create authenticator");

    // Membuat Client Hub Google Sheets
    let hub = Sheets::new(
        hyper::Client::builder().build(hyper_rustls::HttpsConnectorBuilder::new().with_native_roots().expect("REASON").https_or_http().enable_http1().build()),
        auth,
    );

    // The connection never comes back once it is lost, so whoever runs us (docker compose)
    // has to start us again. No entry is lost: it stays pending until it is acknowledged.
    if let Err(e) = consume(&redis_client, &hub, &sheet_id).await {
        eprintln!("Redis error, exiting in {}s: {e}", EXIT_DELAY.as_secs());
        sleep(EXIT_DELAY).await;
        std::process::exit(1);
    }
}

/// Handles entries one by one, in order. Returns only when Redis fails.
async fn consume(redis_client: &redis::Client, hub: &HubType, sheet_id: &str) -> redis::RedisResult<()> {
    let config = AsyncConnectionConfig::new()
        .set_connection_timeout(REDIS_TIMEOUT)
        .set_response_timeout(REDIS_TIMEOUT);
    let mut con = redis_client.get_multiplexed_async_connection_with_config(&config).await?;

    // Ensure the consumer group exists. Starting the group at "0" matches the
    // previous Kafka consumer's `auto.offset.reset=earliest`: a fresh group
    // processes the stream from the beginning. BUSYGROUP just means a prior run
    // already created it, which is harmless.
    let create: Result<(), redis::RedisError> =
        con.xgroup_create_mkstream(STREAM_KEY, GROUP, "0").await;
    match create {
        Ok(()) => println!("Consumer group '{GROUP}' created on '{STREAM_KEY}'"),
        Err(e) if e.to_string().contains("BUSYGROUP") => {
            println!("Consumer group '{GROUP}' already exists")
        }
        Err(e) => return Err(e),
    }

    println!("Worker Ready. Listening for events on '{STREAM_KEY}'...");

    // Pending entries are read with id "0" (messages already assigned to this
    // consumer but not yet acked); brand-new entries are read with ">".
    let pending_opts = StreamReadOptions::default().group(GROUP, CONSUMER).count(1);
    let new_opts = StreamReadOptions::default()
        .group(GROUP, CONSUMER)
        .count(1)
        .block(BLOCK_MS);

    let mut next_deadline_check = Instant::now();
    let mut retry_delay = RETRY_FIRST;

    loop {
        // 1. Take what is not acknowledged yet (left by a crash, or a temporary
        //    failure below), without blocking.
        let pending: StreamReadReply = con.xread_options(&[STREAM_KEY], &["0"], &pending_opts).await?;
        let entry = match first_entry(pending) {
            Some(entry) => entry,
            // 2. Nothing pending — block briefly for new entries.
            None => {
                let new: StreamReadReply = con.xread_options(&[STREAM_KEY], &[">"], &new_opts).await?;
                match first_entry(new) {
                    Some(entry) => entry,
                    // Only when no event is waiting: one of them may move a deadline. And never
                    // beside an event: the job writes by row number, which an event may change.
                    None => {
                        if Instant::now() >= next_deadline_check {
                            next_deadline_check = Instant::now() + DEADLINE_CHECK_INTERVAL;
                            let (hub, sheet_id) = (hub.clone(), sheet_id.to_string());
                            let job = async move { sheets::check_deadlines_job(&hub, &sheet_id).await };
                            if let Err(e) = run_guarded(DEADLINE_CHECK_TIMEOUT, job).await {
                                eprintln!("Deadline check stopped: {e}");
                            }
                        }
                        continue;
                    }
                }
            }
        };

        match handle_entry(hub, sheet_id, &entry).await {
            Ok(()) => {
                let _: () = con.del("sheet_data_cache").await?;
                println!("Cache invalidated");
            }
            Err(EventError::Temporary(e)) => {
                eprintln!("Entry {} failed, next try in {}s: {e}", entry.id, retry_delay.as_secs());
                sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(RETRY_MAX);
                continue;
            }
            Err(EventError::Permanent(e)) => {
                eprintln!("Entry {} cannot be handled, moving it to '{FAILED_KEY}': {e}", entry.id);
                let error: String = e.chars().take(300).collect();
                let mut fields = vec![("id", entry.id.clone().into_bytes()), ("error", error.into_bytes())];
                // As bytes: the data may be here because it is not valid UTF-8.
                if let Some(data) = entry.get::<Vec<u8>>("data") {
                    fields.push(("data", data));
                }
                let _: () = con.xadd(FAILED_KEY, "*", &fields).await?;
            }
        }

        // Ack only now. If we die before this, the entry stays in the pending
        // list and is handled again after the restart (at-least-once).
        let _: () = con.xack(STREAM_KEY, GROUP, &[&entry.id]).await?;
        retry_delay = RETRY_FIRST;
    }
}

/// Redis answers a read of id "0" with the stream and an empty list when nothing
/// is pending, so the presence of the stream says nothing.
fn first_entry(reply: StreamReadReply) -> Option<StreamId> {
    reply.keys.into_iter().flat_map(|stream| stream.ids).next()
}

/// Each entry carries a single `data` field with the JSON EventMessage
/// envelope, same shape as the old Kafka payload.
fn parse_entry(entry: &StreamId) -> Result<EventMessage, EventError> {
    let data: String = entry.get("data")
        .ok_or_else(|| EventError::Permanent("no readable 'data' field".to_string()))?;
    serde_json::from_str(&data).map_err(|e| EventError::Permanent(format!("bad JSON envelope: {e}")))
}

/// An entry id starts with the time in milliseconds at which it was added.
fn published_at(entry_id: &str) -> DateTime<Utc> {
    entry_id.split('-').next()
        .and_then(|ms| ms.parse().ok())
        .and_then(DateTime::from_timestamp_millis)
        .unwrap_or_else(Utc::now)
}

async fn handle_entry(hub: &HubType, sheet_id: &str, entry: &StreamId) -> Result<(), EventError> {
    let event = parse_entry(entry)?;
    let (hub, sheet_id, time) = (hub.clone(), sheet_id.to_string(), published_at(&entry.id));
    run_guarded(EVENT_TIMEOUT, async move { sheets::process_event(&hub, &sheet_id, &event, time).await })
        .await
        .unwrap_or_else(|e| Err(EventError::Temporary(e)))
}

/// Runs work for Google in its own task and with a time limit: the client library has no
/// timeout and panics when the connection breaks in the middle of an answer.
async fn run_guarded<T: Send + 'static>(limit: Duration, work: impl Future<Output = T> + Send + 'static) -> Result<T, String> {
    let mut task = tokio::spawn(work);
    match timeout(limit, &mut task).await {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(_) => {
            task.abort();
            let _ = task.await;
            Err(format!("not finished after {}s", limit.as_secs()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis::{FromRedisValue, Value};

    fn text(s: &str) -> Value {
        Value::BulkString(s.as_bytes().to_vec())
    }

    /// What XREADGROUP answers: a list of [stream, entries].
    fn reply(entries: Vec<Value>) -> StreamReadReply {
        let stream = Value::Array(vec![text(STREAM_KEY), Value::Array(entries)]);
        StreamReadReply::from_redis_value(&Value::Array(vec![stream])).unwrap()
    }

    fn entry(id: &str, fields: Value) -> StreamId {
        first_entry(reply(vec![Value::Array(vec![text(id), fields])])).expect("one entry")
    }

    #[test]
    fn test_no_pending_entries_is_not_an_entry() {
        let nothing_pending = reply(vec![]);
        assert_eq!(nothing_pending.keys.len(), 1);
        assert!(first_entry(nothing_pending).is_none());

        let block_timed_out = StreamReadReply::from_redis_value(&Value::Nil).unwrap();
        assert!(first_entry(block_timed_out).is_none());
    }

    #[test]
    fn test_parse_entry() {
        let good = entry("5-0", Value::Array(vec![text("data"), text(r#"{"event_type":"X","payload":"{}"}"#)]));
        assert_eq!(good.id, "5-0");
        assert_eq!(parse_entry(&good).unwrap().event_type, "X");

        // Nil: the entry was deleted from the stream while it was pending.
        for fields in [
            Value::Nil,
            Value::Array(vec![text("other"), text("x")]),
            Value::Array(vec![text("data"), text("not json")]),
            Value::Array(vec![text("data"), Value::BulkString(vec![0xff])]),
        ] {
            assert!(matches!(parse_entry(&entry("5-0", fields)), Err(EventError::Permanent(_))));
        }
    }

    #[test]
    fn test_published_at() {
        assert_eq!(published_at("1764547200123-4").to_rfc3339(), "2025-12-01T00:00:00.123+00:00");
        assert!((Utc::now() - published_at("nonsense")).num_seconds() < 5);
    }

    #[tokio::test]
    async fn test_run_guarded() {
        assert_eq!(run_guarded(RETRY_MAX, async { 1 }).await, Ok(1));
        assert!(run_guarded(RETRY_MAX, async { panic!("cut off") }).await.is_err());
        assert!(run_guarded(Duration::from_millis(10), std::future::pending::<()>()).await.is_err());
    }
}
