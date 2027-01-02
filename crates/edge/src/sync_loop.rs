//! The orchestrator: the long-poll sync loop, hot-applying configuration
//! (starting and stopping device workers), the buffer uploader, and the
//! daemon entry point.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use edge_protocol::{DeviceConfig, EdgeConfig, EdgeStatus, SyncRequest};
use tokio::time::{interval, sleep};
use tracing::{error, info, warn};

use crate::buffer::{Buffer, UPLOAD_BATCH};
use crate::cloud::Cloud;
use crate::machine;
use crate::retry::Backoff;
use crate::runtime::Shared;
use crate::state::StateDir;

/// How long the cloud may hold a sync open.
const SYNC_WAIT_SECONDS: u32 = 25;

/// Daemon entry point: open state, require pairing, start everything.
/// Returns when the process should exit (Ctrl-C / SIGTERM).
pub async fn daemon(state: StateDir) -> Result<(), String> {
    let token = state
        .token()
        .map_err(|e| e.to_string())?
        .ok_or("not paired — run `schoolos-edge pair <code>` first")?;
    let identity = state
        .identity()
        .map_err(|e| e.to_string())?
        .ok_or("not paired — run `schoolos-edge pair <code>` first")?;

    let buffer = Buffer::open(&state.buffer_path()).map_err(|e| e.to_string())?;
    let cloud = Cloud::new(&identity.cloud_base, Some(token));
    let shared = Arc::new(Shared::new(state.clone(), cloud, buffer, machine::machine_info()));

    // A just-applied update proves itself with a successful sync.
    crate::update::spawn_watchdog(&shared).await;
    // A rollback from a previous run is reported on the next sync.
    if let Ok(Some(report)) = shared.state.take_rollback_report() {
        *shared.rolled_back_from.lock().await = Some(report.rolled_back_from);
    }

    // Run the last known config immediately — Edge works offline.
    match shared.state.config() {
        Ok(Some(config)) => apply_config(&shared, config).await,
        Ok(None) => info!("no stored config yet; waiting for the first sync"),
        Err(e) => warn!(error = %e, "stored config unreadable; waiting for sync"),
    }

    tokio::spawn(uploader(shared.clone()));
    tokio::spawn(sync_loop(shared.clone()));
    tokio::spawn(crate::update::periodic(shared.clone()));

    tokio::signal::ctrl_c().await.ok();
    info!("shutting down");
    Ok(())
}

/// `POST /sync` forever: report status, receive commands, fetch config on
/// version change. Transport failures back off with jitter.
async fn sync_loop(shared: Arc<Shared>) {
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    loop {
        let request = build_request(&shared).await;
        let carried: Vec<String> = request.results.iter().map(|r| r.command_id.clone()).collect();
        // A held sync is cut short when a command finishes, so its result
        // reaches the cloud within a second instead of after the hold. Results
        // the cut request carried are re-sent; applying them is idempotent.
        let outcome = tokio::select! {
            outcome = shared.cloud.sync(&request) => Some(outcome),
            _ = shared.results_ready.notified(), if request.wait_seconds > 0 => None,
        };
        let Some(outcome) = outcome else { continue };
        match outcome {
            Ok(response) => {
                backoff.reset();
                if let Err(e) = shared.buffer.mark_results_delivered(&carried).await {
                    warn!(error = %e, "result ack write failed");
                }
                shared.note_sync_success();
                *shared.rolled_back_from.lock().await = None;

                // A verified update: clear the marker (once).
                match shared.state.clear_pending_update() {
                    Ok(()) => {}
                    Err(e) => warn!(error = %e, "pending-update marker clear failed"),
                }

                let current = shared.config.read().await.as_ref().map(|c| c.version).unwrap_or(0);
                if response.config_version != current {
                    match shared.cloud.config().await {
                        Ok(config) => {
                            info!(version = config.version, "applying config");
                            if let Err(e) = shared.state.write_config(&config) {
                                warn!(error = %e, "config persist failed");
                            }
                            apply_config(&shared, config).await;
                        }
                        Err(e) => warn!(error = %e, "config fetch failed"),
                    }
                }

                for command in response.commands {
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        crate::commands::dispatch(shared, command).await;
                    });
                }
            }
            Err(e) => {
                if e.is_auth_failure() {
                    error!(error = %e, "cloud rejected the edge token — re-pair this Edge");
                } else {
                    warn!(error = %e, "sync failed");
                }
                sleep(backoff.next_delay()).await;
            }
        }
    }
}

/// Build the next sync request: machine, config version, status, and all
/// undelivered command results.
async fn build_request(shared: &Arc<Shared>) -> SyncRequest {
    let config_version = shared.config.read().await.as_ref().map(|c| c.version).unwrap_or(0);
    let stats = shared.buffer.stats().await.unwrap_or_default();
    let results = shared.buffer.pending_results().await.unwrap_or_default();
    let mut devices: Vec<_> = shared.statuses.read().await.values().cloned().collect();
    devices.sort_by(|a, b| a.device_id.cmp(&b.device_id));

    SyncRequest {
        machine: shared.machine.clone(),
        config_version,
        status: EdgeStatus {
            uptime_seconds: shared.started.elapsed().as_secs(),
            buffered_events: stats.events,
            oldest_buffered_at: stats.oldest_buffered_at,
            rolled_back_from: shared.rolled_back_from.lock().await.clone(),
            devices,
        },
        // Pending results go out without a hold.
        wait_seconds: if results.is_empty() { SYNC_WAIT_SECONDS } else { 0 },
        results,
    }
}

/// Reconcile running workers with a new config: stop removed/disabled or
/// changed devices, spawn new ones, and rebind the listener if the port moved.
pub async fn apply_config(shared: &Arc<Shared>, config: EdgeConfig) {
    let wanted: Vec<&DeviceConfig> = config.devices.iter().filter(|d| d.enabled).collect();

    {
        let mut devices = shared.devices.write().await;
        let running: Vec<String> = devices.keys().cloned().collect();
        for id in running {
            match wanted.iter().find(|d| d.id == id) {
                Some(cfg) if devices[&id].config == **cfg => {}
                _ => {
                    if let Some(slot) = devices.remove(&id) {
                        info!(device = %id, "stopping device worker");
                        slot.task.abort();
                    }
                    shared.statuses.write().await.remove(&id);
                }
            }
        }
        for cfg in wanted {
            if !devices.contains_key(&cfg.id) {
                devices.insert(cfg.id.clone(), crate::worker::spawn(shared.clone(), cfg.clone()));
            }
        }
        // Drop allowlist entries for devices that went away.
        let alive: HashSet<String> = devices.keys().cloned().collect();
        shared
            .push_allow
            .write()
            .await
            .retain(|_, device_id| alive.contains(device_id));
    }

    // (Re)bind the listener if the port changed or it isn't running.
    let port = config.listen_port;
    let mut listener = shared.listener.write().await;
    let bound = listener.as_ref().map(|(p, _)| *p);
    let dead = listener.as_ref().map(|(_, h)| h.is_finished()).unwrap_or(false);
    if bound != Some(port) || dead {
        if let Some((_, handle)) = listener.take() {
            handle.abort();
        }
        let shared2 = shared.clone();
        *listener = Some((
            port,
            tokio::spawn(async move {
                if let Err(e) = crate::listener::serve(shared2, port).await {
                    error!(error = %e, port, "push listener died");
                }
            }),
        ));
        info!(port, "push listener bound");
    }

    *shared.config.write().await = Some(config);
}

/// Drain buffered events to the cloud, per device, oldest first. The cloud's
/// cursor trims the buffer.
async fn uploader(shared: Arc<Shared>) {
    let mut tick = interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        upload_once(&shared).await;
    }
}

/// One upload pass over every device with buffered events.
pub async fn upload_once(shared: &Arc<Shared>) {
    let device_ids = shared.buffer.buffered_device_ids().await.unwrap_or_default();
    for device_id in device_ids {
        let events = shared
            .buffer
            .pending_events(&device_id, UPLOAD_BATCH)
            .await
            .unwrap_or_default();
        if events.is_empty() {
            continue;
        }
        let batch = edge_protocol::EventBatch {
            device_id: device_id.clone(),
            events,
        };
        match shared.cloud.post_events(&batch).await {
            Ok(response) => {
                if let Some(cursor) = response.cursor
                    && let Err(e) = shared.buffer.trim_events(&device_id, cursor).await
                {
                    warn!(error = %e, "buffer trim failed");
                }
            }
            // The next tick retries; nothing was trimmed.
            Err(e) if e.retryable() || e.is_auth_failure() => {
                tracing::debug!(error = %e, device = %device_id, "event upload deferred");
                break;
            }
            // Only this terminal's: one the school removed must not hold up the others.
            Err(e) => warn!(error = %e, device = %device_id, "event upload rejected"),
        }
    }
}
