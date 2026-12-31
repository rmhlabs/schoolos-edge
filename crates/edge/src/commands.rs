//! Command dispatch. Sync delivers [`Command`]s; each runs once (the id is an
//! idempotency key backed by the buffer), produces a [`CommandResult`], and
//! the result rides the next sync until acknowledged.

use std::sync::Arc;
use std::time::Duration;

use edge_protocol::{Action, Command, CommandResult, CommandStatus, DirectoryPage};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::drivers::Driver;
use crate::drivers::hikvision::DIRECTORY_PAGE_USERS;
use crate::drivers::hikvision::events::now_rfc3339;
use crate::retry;
use crate::runtime::Shared;

/// Run one command (deduplicated, expiry-checked) and persist its result.
/// Results are picked up by the next sync; a re-sent id returns the stored
/// result instead of running again.
pub async fn dispatch(shared: Arc<Shared>, command: Command) {
    let command_id = command.id.clone();

    match shared.buffer.reschedule_result(&command_id).await {
        Ok(true) => {
            info!(command = %command_id, "re-sent command; stored result re-scheduled");
            shared.results_ready.notify_one();
            return;
        }
        Ok(false) => {}
        Err(e) => {
            warn!(command = %command_id, error = %e, "result dedup check failed");
            return;
        }
    }

    let (status, output, error) = if expired(&command.expires_at) {
        (
            CommandStatus::Expired,
            Value::Null,
            Some(format!("expired at {}", command.expires_at)),
        )
    } else {
        run(&shared, &command).await
    };

    let result = CommandResult {
        command_id: command_id.clone(),
        status,
        finished_at: now_rfc3339(),
        output,
        error,
    };
    if let Err(e) = shared.buffer.put_result(&result).await {
        warn!(command = %command_id, error = %e, "result persist failed");
    }
    shared.results_ready.notify_one();

    // RestartEdge: the result is buffered for the next sync; exit so the
    // service manager brings a fresh process up.
    if matches!(command.action, Action::RestartEdge) {
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            std::process::exit(0);
        });
    }
}

fn expired(expires_at: &str) -> bool {
    match expires_at.trim().parse::<jiff::Timestamp>() {
        Ok(deadline) => jiff::Timestamp::now() > deadline,
        Err(_) => false, // unparsable deadline: run it rather than dropping work
    }
}

type Outcome = (CommandStatus, Value, Option<String>);

fn ok(output: Value) -> Outcome {
    (CommandStatus::Succeeded, output, None)
}

fn fail(error: impl ToString) -> Outcome {
    (CommandStatus::Failed, Value::Null, Some(error.to_string()))
}

fn unsupported(error: impl ToString) -> Outcome {
    (CommandStatus::Unsupported, Value::Null, Some(error.to_string()))
}

async fn run(shared: &Arc<Shared>, command: &Command) -> Outcome {
    match &command.action {
        // ---- edge ---------------------------------------------------------
        Action::Discover { timeout_seconds } => {
            let found = crate::discovery::scan(Duration::from_secs(u64::from(*timeout_seconds))).await;
            let report = edge_protocol::DiscoveryReport { found };
            match shared.cloud.post_discovered(&report).await {
                Ok(()) => ok(json!({ "found": report.found.len() })),
                Err(e) => fail(format!("post discovered: {e}")),
            }
        }
        Action::CheckUpdate => match crate::update::check_once(shared).await {
            Ok(outcome) => ok(outcome),
            Err(e) => fail(e),
        },
        Action::CollectDiagnostics => ok(crate::diagnostics::collect(shared).await),
        Action::RestartEdge => ok(json!({ "restarting": true })),

        // ---- device ---------------------------------------------------------
        Action::Unknown => unsupported("unknown action"),
        action => {
            let Some(device_id) = &command.device_id else {
                return fail("device command without device_id");
            };
            let Some(driver) = shared.device(device_id).await else {
                return fail(format!("unknown or disabled device {device_id}"));
            };
            let Some(config) = shared.devices.read().await.get(device_id).map(|s| s.config.clone()) else {
                return fail(format!("device {device_id} not configured"));
            };
            device_action(shared, &config, &driver, action).await
        }
    }
}

async fn device_action(
    shared: &Arc<Shared>,
    config: &edge_protocol::DeviceConfig,
    driver: &Arc<dyn Driver>,
    action: &Action,
) -> Outcome {
    match action {
        Action::RefreshCapabilities => match crate::worker::report_capabilities(shared, config, driver, true).await {
            Ok(()) => ok(json!({ "reported": true })),
            Err(e) => (e.command_status(), Value::Null, Some(e.to_string())),
        },
        Action::ReadDirectory { include_templates } => match driver.read_directory(*include_templates).await {
            Ok(users) => match post_directory(shared, &config.id, users).await {
                Ok(count) => ok(json!({ "users": count })),
                Err(e) => fail(e),
            },
            Err(e) => (e.command_status(), Value::Null, Some(e.to_string())),
        },
        Action::ReadEvents { from_serial, from, to } => {
            read_events_command(shared, config, driver, *from_serial, from, to).await
        }
        Action::UpsertUser { user } => call(driver.upsert_user(user)).await,
        Action::DeleteUser { device_user_id } => call(driver.delete_user(device_user_id)).await,
        Action::SetCard { device_user_id, card } => call(driver.set_card(device_user_id, card)).await,
        Action::DeleteCard { card_number } => call(driver.delete_card(card_number)).await,
        Action::CaptureCard { timeout_seconds } => {
            let timeout = Duration::from_secs(u64::from(*timeout_seconds).max(5));
            match driver.capture_card(timeout).await {
                Ok(card_number) => ok(json!({ "card_number": card_number })),
                Err(e) => (e.command_status(), Value::Null, Some(e.to_string())),
            }
        }
        Action::CaptureFingerprint {
            finger,
            timeout_seconds,
        } => {
            let timeout = Duration::from_secs(u64::from(*timeout_seconds).max(5));
            match driver.capture_fingerprint(*finger, timeout).await {
                Ok(captured) => ok(json!({
                    "template": captured.template,
                    "quality": captured.quality,
                })),
                Err(e) => (e.command_status(), Value::Null, Some(e.to_string())),
            }
        }
        Action::SetFingerprint {
            device_user_id,
            fingerprint,
        } => call(driver.set_fingerprint(device_user_id, fingerprint)).await,
        Action::DeleteFingerprints {
            device_user_id,
            fingers,
        } => call(driver.delete_fingerprints(device_user_id, fingers)).await,
        Action::Door { door, action } => call(driver.door(*door, *action)).await,
        Action::SyncTime { ntp_server } => {
            let result = match ntp_server {
                Some(server) => driver.configure_ntp(server).await,
                None => driver.set_time().await,
            };
            match result {
                Ok(()) => ok(Value::Null),
                Err(e) => (e.command_status(), Value::Null, Some(e.to_string())),
            }
        }
        Action::ConfigurePush => {
            let (Some(ip), port) = (
                crate::machine::lan_ipv4_towards(&config.host, config.port),
                shared.listen_port().await,
            ) else {
                return fail("no LAN IPv4 address to push to");
            };
            call(driver.configure_push(ip, port, &crate::listener::push_path(&config.id))).await
        }
        Action::Reboot => call(driver.reboot()).await,
        _ => unsupported("action needs no device"),
    }
}

async fn call(result: impl std::future::Future<Output = Result<(), crate::drivers::DriverError>>) -> Outcome {
    match result.await {
        Ok(()) => ok(Value::Null),
        Err(e) => (e.command_status(), Value::Null, Some(e.to_string())),
    }
}

/// `ReadEvents`: serial re-read (or a time window when the device allows it).
/// Events go through the normal buffer + uploader path.
async fn read_events_command(
    shared: &Arc<Shared>,
    config: &edge_protocol::DeviceConfig,
    driver: &Arc<dyn Driver>,
    from_serial: Option<u64>,
    from: &Option<String>,
    to: &Option<String>,
) -> Outcome {
    let device_id = &config.id;
    let result = match (from_serial, from, to) {
        (Some(serial), _, _) => driver.read_events(serial.saturating_sub(1), 5000).await,
        (None, Some(from), Some(to)) => {
            if config.quirks.serial_search_only {
                Err(crate::drivers::DriverError::unsupported(
                    "this firmware cannot search events by time",
                ))
            } else {
                driver.read_events_window(from, to, 5000).await
            }
        }
        _ => Err(crate::drivers::DriverError::unsupported(
            "ReadEvents needs from_serial or a from/to window",
        )),
    };
    match result {
        Ok(events) => {
            let mut count = 0u64;
            let mut max_serial = 0u64;
            for event in &events {
                if let Ok(true) = shared.buffer.insert_event(device_id, event).await {
                    count += 1;
                }
                max_serial = max_serial.max(event.serial);
            }
            if max_serial > 0 {
                let _ = shared.buffer.set_read_cursor(device_id, max_serial).await;
            }
            ok(json!({ "events": count }))
        }
        Err(e) => (e.command_status(), Value::Null, Some(e.to_string())),
    }
}

/// Snapshot the terminal's directory to the cloud in pages.
async fn post_directory(
    shared: &Arc<Shared>,
    device_id: &str,
    users: Vec<edge_protocol::DeviceUser>,
) -> Result<usize, String> {
    let snapshot_id = format!("snap-{}", retry::rand_hex(16));
    let total = users.len();
    let chunks: Vec<_> = users.chunks(DIRECTORY_PAGE_USERS).collect();
    if chunks.is_empty() {
        // Still post one empty last page so the cloud knows the read ran.
        let page = DirectoryPage {
            device_id: device_id.to_string(),
            snapshot_id,
            page: 0,
            last_page: true,
            users: vec![],
        };
        shared.cloud.post_directory(&page).await.map_err(|e| e.to_string())?;
        return Ok(0);
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let page = DirectoryPage {
            device_id: device_id.to_string(),
            snapshot_id: snapshot_id.clone(),
            page: index as u32,
            last_page: index + 1 == chunks.len(),
            users: chunk.to_vec(),
        };
        shared.cloud.post_directory(&page).await.map_err(|e| e.to_string())?;
    }
    Ok(total)
}
