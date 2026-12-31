//! The per-device worker. Each configured terminal gets one: it reads device
//! facts and capabilities (posting a [`CapabilityReport`] when the model or
//! firmware changed), configures LAN push when the terminal supports it,
//! keeps the event read cursor moving, and samples health — work status,
//! credential counts and clock drift — on the configured cadence.

use std::sync::Arc;
use std::time::Duration;

use edge_protocol::{CapabilityReport, DeliveryState, DeviceConfig};
use tokio::sync::Notify;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::drivers::{CapabilityProbe, Driver, DriverError};
use crate::machine;
use crate::runtime::{DeviceSlot, Shared, resolve_ips};

/// How often a device without push is polled.
const POLL_INTERVAL: Duration = Duration::from_secs(7);

/// Catch-up reads at most this many events per round; loops while more come.
const CATCH_UP_BATCH: u32 = 500;

/// Bound on catch-up rounds in one go (25k events) — new events arriving
/// during a catch-up are picked up on the next tick anyway.
const CATCH_UP_MAX_ROUNDS: u32 = 50;

/// A persisted fingerprint of what was last reported, so a capability report
/// goes out only when the terminal changed.
#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
struct ReportedFacts {
    model: Option<String>,
    serial: Option<String>,
    firmware: Option<String>,
}

/// Start a worker for one configured device.
pub fn spawn(shared: Arc<Shared>, config: DeviceConfig) -> DeviceSlot {
    let driver = crate::drivers::build(&config);
    let nudge = Arc::new(Notify::new());
    let task = tokio::spawn(run(shared, config.clone(), driver.clone(), nudge.clone()));
    DeviceSlot {
        config,
        driver,
        nudge,
        task,
    }
}

async fn run(shared: Arc<Shared>, config: DeviceConfig, driver: Arc<dyn Driver>, nudge: Arc<Notify>) {
    let device_id = config.id.clone();
    info!(device = %config.name, host = %config.host, "device worker started");

    // Allow pushes from this terminal's address(es).
    for ip in resolve_ips(&config.host).await {
        shared.push_allow.write().await.insert(ip, device_id.clone());
    }

    if let Err(e) = report_capabilities(&shared, &config, &driver, false).await {
        warn!(device = %config.name, error = %e, "capability report failed");
        shared
            .update_status(&config.id, |s| s.last_error = Some(e.to_string()))
            .await;
    }
    let delivery = configure_push(&shared, &config, &driver).await;
    catch_up(&shared, &config, &driver).await;

    loop {
        let catch_up_every = if delivery == DeliveryState::Push {
            Duration::from_secs(u64::from(catch_up_seconds(&shared).await))
        } else {
            POLL_INTERVAL
        };
        let status_every = Duration::from_secs(u64::from(status_seconds(&shared).await));

        tokio::select! {
            _ = sleep(catch_up_every) => {
                catch_up(&shared, &config, &driver).await;
            }
            _ = sleep(status_every) => {
                status_tick(&shared, &config, &driver).await;
            }
            _ = nudge.notified() => {
                catch_up(&shared, &config, &driver).await;
            }
        }
    }
}

async fn catch_up_seconds(shared: &Shared) -> u32 {
    shared
        .config
        .read()
        .await
        .as_ref()
        .map(|c| c.catch_up_seconds)
        .unwrap_or(60)
}

async fn status_seconds(shared: &Shared) -> u32 {
    shared
        .config
        .read()
        .await
        .as_ref()
        .map(|c| c.status_seconds)
        .unwrap_or(60)
}

/// Read device facts and capabilities; post a report when the model/firmware
/// differs from the last reported one (or `force`).
pub async fn report_capabilities(
    shared: &Arc<Shared>,
    config: &DeviceConfig,
    driver: &Arc<dyn Driver>,
    force: bool,
) -> Result<(), DriverError> {
    let device_id = &config.id;
    let facts = driver.device_facts().await?;
    let probe: CapabilityProbe = driver.capabilities().await?;

    let current = ReportedFacts {
        model: facts.model.clone(),
        serial: facts.serial.clone(),
        firmware: facts.firmware.clone(),
    };
    let path = shared.state.caps_path(device_id);
    let reported: Option<ReportedFacts> = shared.state.read_json(&path).unwrap_or(None);

    shared
        .update_status(device_id, |s| {
            s.firmware = facts.firmware.clone();
        })
        .await;

    if !force && reported.as_ref() == Some(&current) {
        debug!(device = %config.name, "capabilities unchanged; not re-reporting");
        return Ok(());
    }

    let report = CapabilityReport {
        device_id: device_id.clone(),
        vendor: facts.vendor.clone(),
        model: facts.model.clone(),
        serial: facts.serial.clone(),
        firmware: facts.firmware.clone(),
        mac: facts.mac.clone(),
        capabilities: probe.capabilities,
        raw: probe.raw,
    };
    shared
        .cloud
        .post_capabilities(&report)
        .await
        .map_err(|e| DriverError::Other(format!("post capabilities: {e}")))?;
    if let Err(e) = shared.state.write_json(&path, &current) {
        warn!(error = %e, "could not persist capability fingerprint");
    }
    info!(device = %config.name, "capability report posted");
    Ok(())
}

/// Point the terminal's HTTP push at this Edge when the quirk asks for it.
async fn configure_push(shared: &Arc<Shared>, config: &DeviceConfig, driver: &Arc<dyn Driver>) -> DeliveryState {
    if !config.quirks.lan_push {
        return DeliveryState::Poll;
    }
    let (Some(ip), port) = (
        machine::lan_ipv4_towards(&config.host, config.port),
        shared.listen_port().await,
    ) else {
        warn!(device = %config.name, "no LAN IPv4 for push; falling back to polling");
        return DeliveryState::Poll;
    };
    let path = crate::listener::push_path(&config.id);
    match driver.configure_push(ip, port, &path).await {
        Ok(()) => {
            info!(device = %config.name, url = %format!("http://{ip}:{port}{path}"), "terminal pushes to Edge");
            shared
                .update_status(&config.id, |s| s.delivery = DeliveryState::Push)
                .await;
            DeliveryState::Push
        }
        Err(e) => {
            warn!(device = %config.name, error = %e, "push setup failed; polling");
            shared
                .update_status(&config.id, |s| {
                    s.delivery = DeliveryState::Poll;
                    s.last_error = Some(e.to_string());
                })
                .await;
            DeliveryState::Poll
        }
    }
}

/// Drain new events from the terminal into the buffer, advancing the read
/// cursor. Safe to call any time — it resumes after the stored cursor.
pub async fn catch_up(shared: &Arc<Shared>, config: &DeviceConfig, driver: &Arc<dyn Driver>) {
    let device_id = &config.id;
    let mut after = match shared.buffer.read_cursor(device_id).await {
        Ok(cursor) => cursor.max(config.event_cursor.unwrap_or(0)),
        Err(e) => {
            warn!(device = %config.name, error = %e, "read cursor failed");
            config.event_cursor.unwrap_or(0)
        }
    };

    for _ in 0..CATCH_UP_MAX_ROUNDS {
        match driver.read_events(after, CATCH_UP_BATCH).await {
            Ok(events) if events.is_empty() => {
                shared
                    .update_status(device_id, |s| {
                        s.online = true;
                        s.last_error = None;
                    })
                    .await;
                break;
            }
            Ok(events) => {
                let mut count = 0u64;
                for event in &events {
                    match shared.buffer.insert_event(device_id, event).await {
                        Ok(true) => count += 1,
                        Ok(false) => {}
                        Err(e) => warn!(error = %e, "buffer insert failed"),
                    }
                    after = after.max(event.serial);
                }
                if let Err(e) = shared.buffer.set_read_cursor(device_id, after).await {
                    warn!(error = %e, "cursor write failed");
                }
                let last = events.last().map(|e| e.occurred_at.clone());
                shared
                    .update_status(device_id, |s| {
                        s.online = true;
                        s.last_error = None;
                        s.last_serial = Some(after);
                        if let Some(at) = last.clone() {
                            s.last_event_at = Some(at);
                        }
                    })
                    .await;
                if (events.len() as u32) < CATCH_UP_BATCH {
                    break;
                }
                debug!(device = %config.name, count, "catch-up continues");
            }
            Err(e) => {
                let offline = matches!(e, DriverError::Offline(_) | DriverError::Timeout(_));
                shared
                    .update_status(device_id, |s| {
                        s.online = !offline;
                        s.last_error = Some(e.to_string());
                        if offline {
                            s.delivery = DeliveryState::Offline;
                        }
                    })
                    .await;
                debug!(device = %config.name, error = %e, "catch-up failed");
                break;
            }
        }
    }
}

/// Periodic health: work status, counts, clock drift — and a clock set when
/// drift exceeds `max_clock_drift_seconds`.
async fn status_tick(shared: &Arc<Shared>, config: &DeviceConfig, driver: &Arc<dyn Driver>) {
    let device_id = &config.id;

    match driver.work_status().await {
        Ok(work) => {
            shared
                .update_status(device_id, |s| {
                    s.online = true;
                    s.work_status = work;
                    s.last_error = None;
                })
                .await;
        }
        Err(e) => {
            shared
                .update_status(device_id, |s| {
                    if matches!(e, DriverError::Offline(_) | DriverError::Timeout(_)) {
                        s.online = false;
                    }
                    s.last_error = Some(e.to_string());
                })
                .await;
        }
    }

    if let Ok(counts) = driver.counts().await {
        shared
            .update_status(device_id, |s| {
                s.users = counts.users;
                s.users_capacity = counts.users_capacity;
                s.cards = counts.cards;
                s.fingerprints = counts.fingerprints;
            })
            .await;
    }

    match driver.get_time().await {
        Ok(time) => {
            let drift = time.drift_seconds;
            shared
                .update_status(device_id, |s| {
                    s.clock_drift_seconds = drift;
                })
                .await;
            let max = shared
                .config
                .read()
                .await
                .as_ref()
                .map(|c| c.max_clock_drift_seconds)
                .unwrap_or(120);
            if let Some(d) = drift
                && d.unsigned_abs() > u64::from(max)
            {
                info!(device = %config.name, drift = d, "terminal clock drifted; setting time");
                if let Err(e) = driver.set_time().await {
                    warn!(device = %config.name, error = %e, "time set failed");
                }
            }
        }
        Err(e) => debug!(device = %config.name, error = %e, "time read failed"),
    }
}
