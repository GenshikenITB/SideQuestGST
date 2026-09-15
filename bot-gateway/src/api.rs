use axum::{
    routing::post,
    Router,
    Json,
    extract::State,
    http::StatusCode,
};
use std::net::SocketAddr;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use redis::{Client as RedisClient, AsyncCommands};

use crate::events::QUEST_EVENTS;
use crate::models::EventMessage;

#[derive(Clone)]
pub struct ApiState {
    pub redis_client: RedisClient,
}

#[derive(Serialize, Deserialize)]
pub struct WebsiteQuestSubmission {
    pub title: String,
    pub description: String,
    // ini masi ditambahin.
}

// Handler for POST /submit
async fn submit_handler(
    State(state): State<Arc<ApiState>>,
    Json(payload): Json<WebsiteQuestSubmission>,
) -> Result<String, StatusCode> {
    // Wrap the web payload in the shared EventMessage envelope so the sheet
    // worker's `process_event` dispatcher can read it like any bot event.
    // (Previously this sent the raw payload, which failed the worker's
    // `EventMessage` deserialization and silently dropped every submission.)
    let event = EventMessage {
        event_type: "WEB_SUBMISSION".to_string(),
        payload: serde_json::to_string(&payload).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    };
    let event_json = serde_json::to_string(&event).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let mut con = state.redis_client.get_multiplexed_async_connection().await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let _: () = con.xadd(QUEST_EVENTS, "*", &[("data", event_json)]).await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok("Submission received".to_string())
}

async fn invalidate_cache_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<String, StatusCode> {
    let mut con = state.redis_client.get_multiplexed_async_connection().await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let _: () = con.del("sheet_data_cache").await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    println!("Cache invalidated via Webhook!");
    Ok("Cache cleared".to_string())
}

pub async fn start_server(addr: SocketAddr, redis_client: RedisClient) {
    let shared_state = Arc::new(ApiState { redis_client });

    let app = Router::new()
        .route("/api/submit", post(submit_handler))
        .route("/api/invalidate_cache", post(invalidate_cache_handler))
        .with_state(shared_state);

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    println!("HTTP API listening on port {}", addr.port());
    axum::serve(listener, app).await.unwrap();
}