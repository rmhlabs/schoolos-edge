//! Test doubles: a digest-auth ISAPI terminal and a mock SchoolOS cloud,
//! both on `127.0.0.1` with ephemeral ports.

// Each test binary uses a subset of the harness.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::sync::Mutex;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use schoolos_edge::digest::Challenge;
use schoolos_edge::drivers::hikvision::json as hj;

pub const USERNAME: &str = "admin";
pub const PASSWORD: &str = "edge-pass-123";
const NONCE: &str = "0123456789abcdef0123456789abcdef";

pub fn challenge_header() -> String {
    format!("Digest realm=\"isapi\", qop=\"auth\", nonce=\"{NONCE}\"")
}

pub fn challenge() -> Challenge {
    Challenge::parse(&challenge_header()).unwrap()
}

/// Verify a request's digest Authorization (or demand one).
pub fn authorized(headers: &HeaderMap, method: &str) -> bool {
    let Some(header) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    challenge().verify(USERNAME, PASSWORD, method, header)
}

/// The fixture capability report, keyed by its endpoint paths.
pub fn capability_docs() -> Vec<(String, Value)> {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/hikvision_capabilities.json")).expect("fixture parses");
    let mut docs = Vec::new();
    if let Some(map) = fixture.as_object() {
        for (_, entry) in map {
            if let (Some(endpoint), Some(details)) =
                (entry.get("endpoint").and_then(|e| e.as_str()), entry.get("details"))
            {
                docs.push((endpoint.to_string(), details.clone()));
            }
        }
    }
    docs
}

// ---------------------------------------------------------------------------
// Mock ISAPI terminal
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct IsapiState {
    /// `InfoList` records the AcsEvent search serves (serial field inside).
    pub events: Vec<Value>,
    /// `UserInfo` rows the user search serves.
    pub users: Vec<Value>,
    /// `<cmd>` values sent to RemoteControl/door/*.
    pub door_cmds: Vec<String>,
    /// The httpHosts XML most recently PUT.
    pub http_hosts: Vec<String>,
    /// Users upserted via Record/Modify.
    pub written_users: Vec<Value>,
    /// Cards written.
    pub written_cards: Vec<Value>,
    /// Fingerprints written.
    pub written_fingerprints: Vec<Value>,
    /// Raw paths hit, for assertions.
    pub log: Vec<String>,
    /// Behave like firmware that rejects serial-bounded searches and only
    /// answers newest-first searches by major/minor.
    pub reverse_minor_only: bool,
}

pub struct MockIsapi {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<IsapiState>>,
    _task: JoinHandle<()>,
}

/// A `DeviceConfig` pointing at a mock terminal.
pub fn device_config(id: &str, terminal: SocketAddr) -> edge_protocol::DeviceConfig {
    edge_protocol::DeviceConfig {
        id: id.into(),
        name: "Mock terminal".into(),
        driver: edge_protocol::DriverKind::HikvisionIsapi,
        host: terminal.ip().to_string(),
        port: terminal.port(),
        https: false,
        username: Some(USERNAME.into()),
        password: Some(PASSWORD.into()),
        timezone: "Asia/Karachi".into(),
        event_cursor: None,
        quirks: edge_protocol::Quirks {
            serial_search_only: true,
            lan_push: true,
            ..Default::default()
        },
        options: Value::Null,
        enabled: true,
    }
}

impl MockIsapi {
    /// Bind and serve; digest auth on every request.
    pub async fn start() -> Self {
        Self::start_on("127.0.0.1:0").await
    }

    /// Bind a fixed address (the `mock_terminal` example).
    pub async fn start_on(bind: &str) -> Self {
        let state = Arc::new(Mutex::new(IsapiState::default()));
        let app = Router::new().fallback(any(dispatch)).with_state(state.clone());
        let listener = TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            addr,
            state,
            _task: task,
        }
    }

    /// A `DeviceConfig` pointing at this terminal.
    pub fn device_config(&self, id: &str) -> edge_protocol::DeviceConfig {
        device_config(id, self.addr)
    }

    /// Queue an access event row (major 5 / minor 38 by default).
    pub fn add_event(&self, serial: u64, employee: &str) {
        let event = json!({
            "serialNo": serial,
            "time": "2026-12-17T08:00:00",
            "employeeNoString": employee,
            "cardNo": "",
            "currentVerifyMode": "fp",
            "attendanceStatus": "checkIn",
            "doorNo": 1,
            "major": 5,
            "minor": 38,
        });
        self.state.lock().unwrap().events.push(event);
    }
}

/// The catch-all: digest check, then dispatch on `METHOD path`.
async fn dispatch(State(state): State<Arc<Mutex<IsapiState>>>, request: Request) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    {
        let mut st = state.lock().unwrap();
        st.log.push(format!("{method} {path}"));
    }
    if !authorized(request.headers(), &method) {
        return (
            StatusCode::UNAUTHORIZED,
            [("www-authenticate", challenge_header())],
            "auth required",
        )
            .into_response();
    }

    let body = axum::body::to_bytes(request.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let body_text = String::from_utf8_lossy(&body).to_string();

    let mut st = state.lock().unwrap();
    let ok = || Json(json!({"statusCode": 1, "statusString": "OK", "subStatusCode": "ok"})).into_response();
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"statusCode":4,"statusString":"Invalid Operation"})),
        )
            .into_response()
    };

    match (method.as_str(), path.as_str()) {
        ("GET", "/ISAPI/System/deviceInfo") => Json(json!({
            "DeviceInfo": {
                "deviceName": "Mock terminal",
                "deviceID": "255",
                "model": "DS-K1T804AMF",
                "serialNumber": "A1234567890",
                "macAddress": "aa:bb:cc:dd:ee:ff",
                "firmwareVersion": "V1.4.21 build 250101",
            }
        }))
        .into_response(),
        ("GET", "/ISAPI/System/time") => Json(json!({
            "Time": {
                "timeMode": "NTP",
                "timeZone": "CST-5:00:00",
                "localTime": "2026-12-17T08:00:00+05:00",
            }
        }))
        .into_response(),
        ("PUT", "/ISAPI/System/time") => ok(),
        ("PUT", "/ISAPI/System/reboot") => ok(),
        ("GET", "/ISAPI/AccessControl/AcsWorkStatus") => Json(json!({
            "AcsWorkStatus": { "doorStatus": { "open": false }, "mainDoorStatus": "closed" }
        }))
        .into_response(),
        ("GET", "/ISAPI/AccessControl/AcsEventTotalNum") => {
            let total = st
                .events
                .iter()
                .filter_map(|e| hj::i(e, &["serialNo"]))
                .max()
                .unwrap_or(0);
            Json(json!({ "AcsEventTotalNum": { "totalNum": total } })).into_response()
        }
        ("POST", "/ISAPI/AccessControl/AcsEvent") => {
            let cond = hj::block(&json_body, "AcsEventCond");
            let position = hj::i(cond, &["searchResultPosition"]).unwrap_or(0) as usize;
            let max = hj::i(cond, &["maxResults"]).unwrap_or(10) as usize;
            let begin = hj::i(cond, &["beginSerialNo"]).unwrap_or(0) as u64;
            let reverse = cond.get("timeReverseOrder").and_then(Value::as_bool).unwrap_or(false);
            if st.reverse_minor_only && (cond.get("beginSerialNo").is_some() || !reverse) {
                return (StatusCode::BAD_REQUEST, "badParameters").into_response();
            }
            let minor = hj::i(cond, &["minor"]).unwrap_or(0);
            let mut rows: Vec<Value> = st
                .events
                .iter()
                .filter(|e| hj::i(e, &["serialNo"]).unwrap_or(0) as u64 >= begin)
                .filter(|e| minor == 0 || hj::i(e, &["minor"]).unwrap_or(0) == minor)
                .cloned()
                .collect();
            rows.sort_by_key(|e| hj::i(e, &["serialNo"]).unwrap_or(0));
            if reverse {
                rows.reverse();
            }
            let total = rows.len();
            let page: Vec<Value> = rows.into_iter().skip(position).take(max).collect();
            let num = page.len();
            let more = position + num < total;
            Json(json!({
                "AcsEvent": {
                    "searchID": hj::s(cond, &["searchID"]).unwrap_or_default(),
                    "responseStatusStrg": if more { "MORE" } else { "OK" },
                    "numOfMatches": num,
                    "totalMatches": total,
                    "InfoList": page,
                }
            }))
            .into_response()
        }
        ("GET", "/ISAPI/AccessControl/UserInfo/Count") => {
            let n = st.users.len();
            Json(json!({ "UserInfoCount": { "userNumber": n } })).into_response()
        }
        ("GET", "/ISAPI/AccessControl/CardInfo/Count") => {
            let n = st.written_cards.len();
            Json(json!({ "CardInfoCount": { "cardNumber": n } })).into_response()
        }
        ("POST", "/ISAPI/AccessControl/UserInfo/Search") => {
            let cond = hj::block(&json_body, "UserInfoSearchCond");
            let position = hj::i(cond, &["searchResultPosition"]).unwrap_or(0) as usize;
            let max = hj::i(cond, &["maxResults"]).unwrap_or(10) as usize;
            let filter: Vec<String> = hj::list(hj::get(cond, "EmployeeNoList"))
                .iter()
                .filter_map(|e| hj::s(e, &["employeeNo"]))
                .collect();
            let mut rows: Vec<Value> = st
                .users
                .iter()
                .filter(|u| filter.is_empty() || filter.contains(&hj::s(u, &["employeeNo"]).unwrap_or_default()))
                .cloned()
                .collect();
            let total = rows.len();
            let page: Vec<Value> = rows.split_off(position.min(rows.len())).into_iter().take(max).collect();
            Json(json!({
                "UserInfoSearch": {
                    "searchID": hj::s(cond, &["searchID"]).unwrap_or_default(),
                    "responseStatusStrg": "OK",
                    "numOfMatches": page.len(),
                    "totalMatches": total,
                    "UserInfo": page,
                }
            }))
            .into_response()
        }
        ("POST", "/ISAPI/AccessControl/CardInfo/Search") => Json(json!({
            "CardInfoSearch": {
                "responseStatusStrg": "NO MATCH",
                "numOfMatches": 0,
                "totalMatches": 0,
                "CardInfo": [],
            }
        }))
        .into_response(),
        ("POST", "/ISAPI/AccessControl/UserInfo/Record") | ("PUT", "/ISAPI/AccessControl/UserInfo/Modify") => {
            st.written_users.push(hj::block(&json_body, "UserInfo").clone());
            // Also make it visible to later searches.
            let info = hj::block(&json_body, "UserInfo").clone();
            if let Some(id) = hj::s(&info, &["employeeNo"]) {
                st.users.retain(|u| hj::s(u, &["employeeNo"]) != Some(id.clone()));
                st.users.push(info);
            }
            ok()
        }
        ("PUT", "/ISAPI/AccessControl/UserInfo/Delete") | ("DELETE", "/ISAPI/AccessControl/UserInfo/Delete") => {
            let ids: Vec<String> = hj::list(
                hj::path(&json_body, &["UserInfoDelCond", "EmployeeNoList"])
                    .or_else(|| hj::path(&json_body, &["UserInfoDetail", "EmployeeNoList"])),
            )
            .iter()
            .filter_map(|e| hj::s(e, &["employeeNo"]))
            .collect();
            st.users
                .retain(|u| !ids.contains(&hj::s(u, &["employeeNo"]).unwrap_or_default()));
            ok()
        }
        ("POST", "/ISAPI/AccessControl/CardInfo/Record") | ("PUT", "/ISAPI/AccessControl/CardInfo/Modify") => {
            st.written_cards.push(hj::block(&json_body, "CardInfo").clone());
            ok()
        }
        ("PUT", "/ISAPI/AccessControl/CardInfo/Delete") | ("DELETE", "/ISAPI/AccessControl/CardInfo/Delete") => ok(),
        ("POST", "/ISAPI/AccessControl/FingerPrintDownload") | ("POST", "/ISAPI/AccessControl/FingerPrint/SetUp") => {
            st.written_fingerprints
                .push(hj::block(&json_body, "FingerPrintCfg").clone());
            Json(json!({
                "FingerPrintStatus": {
                    "StatusList": [{ "cardReaderNo": 1, "cardReaderRecvStatus": 1 }]
                }
            }))
            .into_response()
        }
        ("PUT", "/ISAPI/AccessControl/FingerPrint/Delete") => ok(),
        ("GET", "/ISAPI/AccessControl/CaptureCardInfo") => {
            Json(json!({ "CardInfo": { "cardNo": "99887766" } })).into_response()
        }
        ("POST", "/ISAPI/AccessControl/CaptureFingerPrint") => Json(json!({
            "CaptureFingerPrint": {
                "fingerNo": 1,
                "fingerData": "VGVzdFRlbXBsYXRl",
                "fingerPrintQuality": 87,
            }
        }))
        .into_response(),
        _ if path.starts_with("/ISAPI/Event/notification/httpHosts") && method == "PUT" => {
            st.http_hosts.push(body_text);
            ok()
        }
        ("GET", "/ISAPI/Event/notification/httpHosts") => {
            Json(json!({ "HttpHostNotificationList": { "HttpHostNotification": [] } })).into_response()
        }
        _ if path.starts_with("/ISAPI/AccessControl/RemoteControl/door/") && method == "PUT" => {
            let cmd = body_text
                .split("<cmd>")
                .nth(1)
                .and_then(|s| s.split("</cmd>").next())
                .unwrap_or("")
                .to_string();
            st.door_cmds.push(cmd);
            ok()
        }
        // Capability endpoints from the fixture.
        _ => {
            if method == "GET" {
                for (endpoint, doc) in capability_docs() {
                    if endpoint == path {
                        return Json(doc).into_response();
                    }
                }
            }
            not_found()
        }
    }
}

// ---------------------------------------------------------------------------
// Mock SchoolOS cloud
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct CloudState {
    pub pair_calls: usize,
    pub sync_requests: Vec<Value>,
    pub config_requests: usize,
    pub event_batches: Vec<edge_protocol::EventBatch>,
    pub capability_reports: Vec<edge_protocol::CapabilityReport>,
    pub directory_pages: Vec<Value>,
    pub discovered_reports: usize,
    /// Commands the next sync hands out.
    pub commands: Vec<edge_protocol::Command>,
    pub config: Option<edge_protocol::EdgeConfig>,
    /// Terminals the school removed: their events are refused.
    pub removed_devices: Vec<String>,
}

pub struct MockCloud {
    pub addr: SocketAddr,
    pub base: String,
    pub state: Arc<Mutex<CloudState>>,
    _task: JoinHandle<()>,
}

impl MockCloud {
    pub async fn start() -> Self {
        Self::start_on("127.0.0.1:0").await
    }

    pub async fn start_on(bind: &str) -> Self {
        let state = Arc::new(Mutex::new(CloudState::default()));
        let app = Router::new()
            .route("/api/v1/edge/pair", axum::routing::post(cloud_pair))
            .route("/api/v1/edge/sync", axum::routing::post(cloud_sync))
            .route("/api/v1/edge/config", axum::routing::get(cloud_config))
            .route("/api/v1/edge/events", axum::routing::post(cloud_events))
            .route("/api/v1/edge/capabilities", axum::routing::post(cloud_caps))
            .route("/api/v1/edge/directory", axum::routing::post(cloud_directory))
            .route("/api/v1/edge/discovered", axum::routing::post(cloud_discovered))
            .route(
                "/api/v1/edge/update",
                axum::routing::get(|| async { StatusCode::NO_CONTENT }),
            )
            .with_state(state.clone());
        let listener = TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            addr,
            base: format!("http://{addr}"),
            state,
            _task: task,
        }
    }
}

pub const EDGE_TOKEN: &str = "soe_test_token";

/// The mock cloud knows every pairing code but this one.
pub const UNKNOWN_CODE: &str = "WRONG";

fn bad_auth(headers: &HeaderMap) -> bool {
    !headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == format!("Bearer {EDGE_TOKEN}"))
        .unwrap_or(false)
}

async fn cloud_pair(State(state): State<Arc<Mutex<CloudState>>>, Json(body): Json<Value>) -> Response {
    state.lock().unwrap().pair_calls += 1;
    if body["code"] == UNKNOWN_CODE {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!({
        "edge_id": "edge_01",
        "token": EDGE_TOKEN,
        "tenant_name": "Test School",
        "campus_name": "Main Campus",
    }))
    .into_response()
}

async fn cloud_sync(
    State(state): State<Arc<Mutex<CloudState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if bad_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut st = state.lock().unwrap();
    st.sync_requests.push(body);
    let commands = std::mem::take(&mut st.commands);
    let config_version = st.config.as_ref().map(|c| c.version).unwrap_or(0);
    Json(edge_protocol::SyncResponse {
        config_version,
        commands,
        server_time: "2026-12-17T03:00:00Z".into(),
    })
    .into_response()
}

async fn cloud_config(State(state): State<Arc<Mutex<CloudState>>>, headers: HeaderMap) -> Response {
    if bad_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut st = state.lock().unwrap();
    st.config_requests += 1;
    match &st.config {
        Some(c) => Json(c.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn cloud_events(
    State(state): State<Arc<Mutex<CloudState>>>,
    headers: HeaderMap,
    Json(batch): Json<edge_protocol::EventBatch>,
) -> Response {
    if bad_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if state.lock().unwrap().removed_devices.contains(&batch.device_id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let accepted = batch.events.len() as u32;
    let cursor = batch.events.iter().map(|e| e.serial).max();
    state.lock().unwrap().event_batches.push(batch);
    Json(edge_protocol::EventBatchResponse {
        accepted,
        duplicates: 0,
        cursor,
    })
    .into_response()
}

async fn cloud_caps(
    State(state): State<Arc<Mutex<CloudState>>>,
    headers: HeaderMap,
    Json(report): Json<edge_protocol::CapabilityReport>,
) -> Response {
    if bad_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    state.lock().unwrap().capability_reports.push(report);
    Json(json!({})).into_response()
}

async fn cloud_directory(
    State(state): State<Arc<Mutex<CloudState>>>,
    headers: HeaderMap,
    Json(page): Json<Value>,
) -> Response {
    if bad_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    state.lock().unwrap().directory_pages.push(page);
    Json(json!({})).into_response()
}

async fn cloud_discovered(
    State(state): State<Arc<Mutex<CloudState>>>,
    headers: HeaderMap,
    Json(_report): Json<Value>,
) -> Response {
    if bad_auth(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    state.lock().unwrap().discovered_reports += 1;
    Json(json!({})).into_response()
}
