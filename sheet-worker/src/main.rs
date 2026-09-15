mod models;
mod sheets;

use google_sheets4::{hyper, hyper_rustls, oauth2, Sheets};
use redis::streams::{StreamReadOptions, StreamReadReply};
use redis::AsyncCommands;
use std::env;
use std::time::Duration;
use tokio::time::sleep;

use crate::models::EventMessage;

/// Redis Stream key carrying quest events from the bot (formerly the
/// `quest.events` Kafka topic) plus its consumer-group identity.
const STREAM_KEY: &str = "quest.events";
const GROUP: &str = "sheet_worker_group";
const CONSUMER: &str = "sheet-worker";

/// How long (ms) XREADGROUP blocks for new entries before looping. A finite
/// block keeps the connection warm and surfaces drops; `0` would block forever.
const BLOCK_MS: usize = 5_000;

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

    let mut con = redis_client
        .get_multiplexed_async_connection()
        .await
        .expect("Failed to connect to Redis");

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
        Err(e) => panic!("Failed to create consumer group: {e}"),
    }

    println!("Worker Ready. Listening for events on '{STREAM_KEY}'...");

    let hub_clone = hub.clone();
    let sheet_id_clone = sheet_id.clone();

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(600));
        loop {
            interval.tick().await;
            sheets::check_deadlines_job(&hub_clone, &sheet_id_clone).await;
        }
    });

    // Pending entries are read with id "0" (messages already assigned to this
    // consumer but not yet acked); brand-new entries are read with ">".
    let pending_opts = StreamReadOptions::default().group(GROUP, CONSUMER).count(1);
    let new_opts = StreamReadOptions::default()
        .group(GROUP, CONSUMER)
        .count(1)
        .block(BLOCK_MS);

    loop {
        // 1. Reclaim anything left pending from a previous run (crash recovery),
        //    without blocking.
        let mut batch: StreamReadReply =
            match con.xread_options(&[STREAM_KEY], &["0"], &pending_opts).await {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("Redis read error: {e}");
                    sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };

        // 2. Nothing pending — block briefly for new entries.
        if batch.keys.is_empty() {
            batch = match con.xread_options(&[STREAM_KEY], &[">"], &new_opts).await {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("Redis read error: {e}");
                    sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
        }

        for stream in batch.keys {
            for entry in stream.ids {
                // Each entry carries a single `data` field with the JSON
                // EventMessage envelope, same shape as the old Kafka payload.
                let Some(data) = entry.get::<String>("data") else {
                    eprintln!("Stream entry {} has no 'data' field", entry.id);
                    continue;
                };

                match serde_json::from_str::<EventMessage>(&data) {
                    Ok(event) => {
                        sheets::process_event(&hub, &sheet_id, event).await;

                        let _: () = con.del("sheet_data_cache").await.unwrap_or_else(|e| eprintln!("Redis error: {e}"));
                        println!("Cache invalidated");

                        // Ack only after processing. If we die before this, the
                        // entry stays in the pending list and is redelivered on
                        // the next startup — at-least-once, unlike Kafka's
                        // async auto-commit which could drop in-flight events.
                        let ack: Result<(), redis::RedisError> =
                            con.xack(STREAM_KEY, GROUP, std::slice::from_ref(&entry.id)).await;
                        if let Err(e) = ack {
                            eprintln!("Failed to ack {}: {e}", entry.id);
                        }
                    }
                    Err(_) => eprintln!("Malformed JSON received in entry {}", entry.id),
                }
            }
        }
    }
}
