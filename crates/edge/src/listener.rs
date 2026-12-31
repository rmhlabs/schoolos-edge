//! The LAN push listener. Terminals POST `EventNotificationAlert` payloads —
//! plain JSON, or `multipart/form-data` carrying a JSON part — to
//! `POST /push/<device_id>`. Only source IPs of configured devices are
//! accepted. Heartbeats mark the device online; events go straight into the
//! buffer before they are ever uploaded.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Bytes, to_bytes};
use axum::extract::{ConnectInfo, FromRequest, Multipart, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use edge_protocol::DeliveryState;
use serde_json::Value;
use tokio::net::TcpListener;
use tracing::{debug, warn};

use crate::drivers::PushOutcome;
use crate::runtime::Shared;

/// Largest push body we will read (16 MiB — generous for an event payload).
const BODY_LIMIT: usize = 16 * 1024 * 1024;

/// The per-device URL path terminals push to: `http://<edge>:<port><path>`.
pub fn push_path(device_id: &str) -> String {
    format!("/push/{device_id}")
}

/// Bind `0.0.0.0:port` and serve until the task is aborted.
pub async fn serve(shared: Arc<Shared>, port: u16) -> std::io::Result<()> {
    let app = Router::new()
        .route("/push/{device_id}", post(push))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(shared);
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await
}

async fn push(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(device_id): Path<String>,
    request: Request,
) -> Response {
    // Only configured terminals may push, and only to their own path.
    let allowed = shared
        .push_allow
        .read()
        .await
        .get(&peer.ip())
        .map(|id| id == &device_id)
        .unwrap_or(false);
    if !allowed {
        debug!(ip = %peer.ip(), device = %device_id, "push from unlisted source");
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(driver) = shared.device(&device_id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let bodies = extract_bodies(request).await;
    if bodies.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let mut events = Vec::new();
    let mut heartbeat = false;
    let mut parsed_any = false;
    for body in bodies {
        match parse_with_driver(&driver, &body) {
            Ok(outcome) => {
                parsed_any = true;
                heartbeat |= outcome.heartbeat;
                events.extend(outcome.events);
            }
            Err(e) => debug!(device = %device_id, error = %e, "push part not an event"),
        }
    }
    if !parsed_any {
        return StatusCode::BAD_REQUEST.into_response();
    }

    // Buffer before anything else: at-least-once.
    let mut highest: Option<u64> = None;
    for event in &events {
        match shared.buffer.insert_event(&device_id, event).await {
            Ok(_) => highest = Some(highest.map_or(event.serial, |h: u64| h.max(event.serial))),
            Err(e) => warn!(device = %device_id, error = %e, "buffer insert failed"),
        }
    }

    let last_event_at = events.last().map(|e| e.occurred_at.clone());
    let mut gap = false;
    shared
        .update_status(&device_id, |s| {
            s.online = true;
            s.delivery = DeliveryState::Push;
            s.last_error = None;
            if let Some(at) = last_event_at {
                s.last_event_at = Some(at);
            }
            if let Some(serial) = highest {
                gap = s.last_serial.map(|prev| serial > prev + 1).unwrap_or(false);
                s.last_serial = Some(serial);
            }
        })
        .await;
    // A push that skips serials means we missed events — catch up by polling.
    if gap {
        shared.nudge(&device_id).await;
    }
    if heartbeat && events.is_empty() {
        debug!(device = %device_id, "heartbeat");
    }
    StatusCode::OK.into_response()
}

/// Try the body as JSON (what the driver expects); on failure, convert it
/// from XML first — some firmware sends `EventNotificationAlert` as XML.
fn parse_with_driver(
    driver: &Arc<dyn crate::drivers::Driver>,
    body: &[u8],
) -> Result<PushOutcome, crate::drivers::DriverError> {
    match driver.parse_push(body) {
        Ok(outcome) => Ok(outcome),
        Err(first) => match crate::xmlconv::xml_to_value(body) {
            Ok(value) => {
                let as_json = serde_json::to_vec(&value).unwrap_or_default();
                driver.parse_push(&as_json)
            }
            Err(_) => Err(first),
        },
    }
}

/// Pull candidate event payloads out of the request: the whole body for JSON,
/// or every part of a multipart body (Hikvision wraps the JSON in a part
/// named `event_log` / `AccessControllerEvent`).
async fn extract_bodies(request: Request) -> Vec<Bytes> {
    let is_multipart = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.starts_with("multipart/"))
        .unwrap_or(false);

    if !is_multipart {
        return match to_bytes(request.into_body(), BODY_LIMIT).await {
            Ok(body) if !body.is_empty() => vec![body],
            _ => vec![],
        };
    }

    let mut bodies = Vec::new();
    let mut multipart = match Multipart::from_request(request, &()).await {
        Ok(m) => m,
        Err(e) => {
            debug!(error = %e, "bad multipart body");
            return bodies;
        }
    };
    while let Ok(Some(field)) = multipart.next_field().await {
        match field.bytes().await {
            Ok(bytes) if !bytes.is_empty() => bodies.push(bytes),
            _ => {}
        }
    }
    bodies
}

/// Expose for tests/diagnostics: does this JSON look like a push payload?
pub fn looks_like_event(value: &Value) -> bool {
    !crate::drivers::hikvision::json::block(value, "EventNotificationAlert").is_null()
        || value.get("eventType").is_some()
        || value.get("AccessControllerEvent").is_some()
}
