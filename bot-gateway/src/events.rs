use poise::Context;
use redis::AsyncCommands;

use crate::models::EventMessage;
use crate::Data;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Redis Stream key that carries quest events from the bot to the sheet worker.
///
/// Replaces the former `quest.events` Kafka topic; the name is kept so existing
/// documentation and tooling still line up.
pub const QUEST_EVENTS: &str = "quest.events";

/// Publish an event onto the `quest.events` Redis Stream.
///
/// The entry holds a single `data` field containing the JSON `EventMessage`
/// envelope, so the on-the-wire message is identical to what the Kafka topic
/// carried — only the transport changed.
pub async fn publish_event(
    ctx: Context<'_, Data, Error>,
    event_type: &str,
    payload: &impl serde::Serialize,
) -> Result<(), Error> {
    let payload_json = serde_json::to_string(payload)?;
    let event = EventMessage {
        event_type: event_type.to_string(),
        payload: payload_json,
    };
    let msg_json = serde_json::to_string(&event)?;

    let mut con = ctx.data().redis_client.get_multiplexed_async_connection().await?;
    let _: () = con.xadd(QUEST_EVENTS, "*", &[("data", msg_json)]).await?;

    Ok(())
}
