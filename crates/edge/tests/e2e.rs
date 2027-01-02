//! End to end: pair against the mock cloud, apply a config, let the worker
//! read events off the mock terminal, upload them, and have the cloud cursor
//! trim the buffer. Plus command dispatch and the LAN push listener.

mod support;

use std::sync::Arc;
use std::time::Duration;

use edge_protocol::{Action, Command, EdgeConfig};
use schoolos_edge::buffer::Buffer;
use schoolos_edge::cloud::Cloud;
use schoolos_edge::machine::machine_info;
use schoolos_edge::runtime::Shared;
use schoolos_edge::state::StateDir;
use schoolos_edge::sync_loop;
use support::{MockCloud, MockIsapi};

/// Poll a synchronous probe until it yields, ~`tries` * 50ms.
async fn wait_for<T>(mut what: impl FnMut() -> Option<T>, tries: usize) -> Option<T> {
    for _ in 0..tries {
        if let Some(v) = what() {
            return Some(v);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// Poll an async probe until it yields.
async fn wait_for_async<T, F, Fut>(mut what: F, tries: usize) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    for _ in 0..tries {
        if let Some(v) = what().await {
            return Some(v);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn test_shared(cloud: &MockCloud) -> (tempfile::TempDir, Arc<Shared>) {
    let dir = tempfile::tempdir().unwrap();
    let state = StateDir::open_at(dir.path().to_path_buf()).unwrap();
    let buffer = Buffer::open(&state.buffer_path()).unwrap();
    let client = Cloud::new(&cloud.base, Some(support::EDGE_TOKEN.into()));
    let shared = Arc::new(Shared::new(state, client, buffer, machine_info()));
    (dir, shared)
}

fn edge_config(device: Option<edge_protocol::DeviceConfig>, listen_port: u16) -> EdgeConfig {
    EdgeConfig {
        version: 3,
        edge_id: "edge_01".into(),
        name: "Test edge".into(),
        channel: "stable".into(),
        listen_port,
        catch_up_seconds: 3600,
        status_seconds: 3600,
        max_clock_drift_seconds: 120,
        devices: device.into_iter().collect(),
    }
}

#[tokio::test]
async fn pair_stores_token_and_identity() {
    let cloud = MockCloud::start().await;
    let client = Cloud::new(&cloud.base, None);
    let response = client
        .pair(&edge_protocol::PairRequest {
            code: "ABCD-1234".into(),
            machine: machine_info(),
        })
        .await
        .unwrap();
    assert!(response.token.starts_with("soe_"));
    assert_eq!(cloud.state.lock().unwrap().pair_calls, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_reads_events_and_upload_trims_the_buffer() {
    let isapi = MockIsapi::start().await;
    for serial in 1..=7u64 {
        isapi.add_event(serial, "7");
    }
    let cloud = MockCloud::start().await;
    let (_dir, shared) = test_shared(&cloud).await;

    let config = edge_config(Some(isapi.device_config("dev-1")), free_port());
    sync_loop::apply_config(&shared, config).await;

    // The worker catches up on start.
    let count = wait_for_async(
        || async {
            shared
                .buffer
                .stats()
                .await
                .ok()
                .filter(|s| s.events > 0)
                .map(|s| s.events)
        },
        100,
    )
    .await;
    assert_eq!(count, Some(7), "worker should have buffered all events");

    // A capability report went out during startup.
    assert!(
        wait_for(
            || {
                let n = cloud.state.lock().unwrap().capability_reports.len();
                (n > 0).then_some(n)
            },
            40,
        )
        .await
        .is_some()
    );
    let report = cloud.state.lock().unwrap().capability_reports[0].clone();
    assert_eq!(report.device_id, "dev-1");
    assert_eq!(report.model.as_deref(), Some("DS-K1T804AMF"));

    // Upload → cloud got the batch, buffer trimmed by the returned cursor.
    sync_loop::upload_once(&shared).await;
    let batches = cloud.state.lock().unwrap().event_batches.len();
    assert_eq!(batches, 1);
    let batch = cloud.state.lock().unwrap().event_batches[0].clone();
    assert_eq!(batch.events.len(), 7);
    assert_eq!(batch.events[0].kind, edge_protocol::EventKind::AccessGranted);
    assert_eq!(shared.buffer.stats().await.unwrap().events, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_arrives_over_http_and_is_buffered() {
    let isapi = MockIsapi::start().await;
    let cloud = MockCloud::start().await;
    let (_dir, shared) = test_shared(&cloud).await;

    let port = free_port();
    let mut device = isapi.device_config("dev-1");
    device.quirks.lan_push = true;
    sync_loop::apply_config(&shared, edge_config(Some(device), port)).await;

    // Wait until the worker has registered the allowlist and bound the port.
    let ready = wait_for(
        || {
            shared
                .push_allow
                .try_read()
                .ok()
                .and_then(|m| m.values().next().cloned())
        },
        100,
    )
    .await;
    assert_eq!(ready.as_deref(), Some("dev-1"));
    tokio::time::sleep(Duration::from_millis(100)).await; // listener bind

    let http = reqwest::Client::new();
    let push = serde_json::json!({
        "EventNotificationAlert": {
            "eventType": "AccessControllerEvent",
            "AccessControllerEvent": {
                "serialNo": 9001,
                "time": "2026-12-17T09:00:00",
                "employeeNoString": "7",
                "currentVerifyMode": "fp",
                "majorEventType": 5,
                "subEventType": 38,
                "attendanceStatus": "checkIn",
            }
        }
    });
    let response = http
        .post(format!("http://127.0.0.1:{port}/push/dev-1"))
        .json(&push)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(shared.buffer.stats().await.unwrap().events, 1);
    let events = shared.buffer.pending_events("dev-1", 10).await.unwrap();
    assert_eq!(events[0].serial, 9001);
    assert_eq!(events[0].source, edge_protocol::EventSource::Push);

    // Multipart push (Hikvision's usual form).
    let part = reqwest::multipart::Part::text(push.to_string());
    let form = reqwest::multipart::Form::new().part("event_log", part);
    let response = http
        .post(format!("http://127.0.0.1:{port}/push/dev-1"))
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    // A wrong device path is refused even from an allowed IP.
    let response = http
        .post(format!("http://127.0.0.1:{port}/push/other-device"))
        .json(&push)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    // A heartbeat is accepted and marks the device online.
    let response = http
        .post(format!("http://127.0.0.1:{port}/push/dev-1"))
        .json(&serde_json::json!({ "eventType": "heartbeat" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let status = shared.statuses.read().await.get("dev-1").cloned().unwrap();
    assert!(status.online);
    assert_eq!(status.delivery, edge_protocol::DeliveryState::Push);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_run_once_and_results_are_replayed() {
    let isapi = MockIsapi::start().await;
    let cloud = MockCloud::start().await;
    let (_dir, shared) = test_shared(&cloud).await;
    sync_loop::apply_config(&shared, edge_config(Some(isapi.device_config("dev-1")), free_port())).await;

    // Wait for the worker slot.
    let ready = wait_for(|| shared.devices.try_read().ok().map(|d| d.contains_key("dev-1")), 100).await;
    assert_eq!(ready, Some(true));

    let command = Command {
        id: "cmd-1".into(),
        device_id: Some("dev-1".into()),
        expires_at: "2999-01-01T00:00:00Z".into(),
        action: Action::Door {
            door: 1,
            action: edge_protocol::DoorAction::Open,
        },
    };
    schoolos_edge::commands::dispatch(shared.clone(), command.clone()).await;
    let results = shared.buffer.pending_results().await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, edge_protocol::CommandStatus::Succeeded);
    assert_eq!(isapi.state.lock().unwrap().door_cmds.len(), 1);

    // Re-sent: stored result re-scheduled, command not run again.
    schoolos_edge::commands::dispatch(shared.clone(), command).await;
    assert_eq!(isapi.state.lock().unwrap().door_cmds.len(), 1);
    assert_eq!(shared.buffer.pending_results().await.unwrap().len(), 1);

    // An expired command reports Expired without running.
    schoolos_edge::commands::dispatch(
        shared.clone(),
        Command {
            id: "cmd-2".into(),
            device_id: Some("dev-1".into()),
            expires_at: "2000-01-01T00:00:00Z".into(),
            action: Action::Door {
                door: 1,
                action: edge_protocol::DoorAction::Close,
            },
        },
    )
    .await;
    let results = shared.buffer.pending_results().await.unwrap();
    let expired = results.iter().find(|r| r.command_id == "cmd-2").unwrap();
    assert_eq!(expired.status, edge_protocol::CommandStatus::Expired);
    assert_eq!(isapi.state.lock().unwrap().door_cmds.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_changes_start_and_stop_workers() {
    let isapi = MockIsapi::start().await;
    let cloud = MockCloud::start().await;
    let (_dir, shared) = test_shared(&cloud).await;

    sync_loop::apply_config(&shared, edge_config(Some(isapi.device_config("dev-1")), free_port())).await;
    assert!(shared.devices.read().await.contains_key("dev-1"));

    // Empty config → worker stopped and status dropped.
    sync_loop::apply_config(&shared, edge_config(None, free_port())).await;
    assert!(!shared.devices.read().await.contains_key("dev-1"));
    assert!(!shared.statuses.read().await.contains_key("dev-1"));
}

#[tokio::test]
async fn a_removed_terminal_does_not_hold_up_the_others() {
    let cloud = MockCloud::start().await;
    cloud.state.lock().unwrap().removed_devices.push("a-removed".into());
    let (_dir, shared) = test_shared(&cloud).await;
    for device in ["a-removed", "b-gate"] {
        let event = serde_json::from_value(serde_json::json!({
            "serial": 1,
            "occurred_at": "2026-12-17T03:00:00Z",
            "kind": "access_granted",
            "source": "poll",
        }))
        .unwrap();
        shared.buffer.insert_event(device, &event).await.unwrap();
    }

    sync_loop::upload_once(&shared).await;

    assert_eq!(cloud.state.lock().unwrap().event_batches.len(), 1);
    assert_eq!(shared.buffer.buffered_device_ids().await.unwrap(), vec!["a-removed"]);
}
