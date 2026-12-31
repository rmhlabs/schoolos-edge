//! Shared runtime state: the applied config, live device workers, per-device
//! health and the push allowlist. The sync loop, device workers, the LAN
//! listener and the command dispatcher all go through [`Shared`].

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use edge_protocol::{DeliveryState, DeviceConfig, DeviceStatus, EdgeConfig, MachineInfo};
use serde_json::Value;
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::task::JoinHandle;

use crate::buffer::Buffer;
use crate::cloud::Cloud;
use crate::drivers::Driver;
use crate::state::StateDir;

/// Port the listener binds when no config has arrived yet — the cloud-side
/// default (`devices.edge_listen_port`).
pub const DEFAULT_LISTEN_PORT: u16 = 7380;

/// One managed device: its driver, its worker task and a way to poke it.
pub struct DeviceSlot {
    pub config: DeviceConfig,
    pub driver: Arc<dyn Driver>,
    /// Fired when a push shows a serial gap or a command wants a fresh read —
    /// the worker catches up at once.
    pub nudge: Arc<Notify>,
    pub task: JoinHandle<()>,
}

/// Everything the Edge runtime shares between tasks.
pub struct Shared {
    pub state: StateDir,
    pub buffer: Buffer,
    pub cloud: Cloud,
    pub machine: MachineInfo,
    pub started: Instant,
    /// The config currently applied; `None` until the first fetch.
    pub config: RwLock<Option<EdgeConfig>>,
    /// device_id → live worker.
    pub devices: RwLock<HashMap<String, DeviceSlot>>,
    /// device_id → last reported health, sent on every sync.
    pub statuses: RwLock<HashMap<String, DeviceStatus>>,
    /// Source IPs allowed to push → device_id.
    pub push_allow: RwLock<HashMap<IpAddr, String>>,
    /// The LAN listener task and the port it is bound to.
    pub listener: RwLock<Option<(u16, JoinHandle<()>)>>,
    /// Successful syncs since start — the update watchdog watches this.
    pub successful_syncs: AtomicU64,
    /// Sent in status until the first sync after a rollback succeeds.
    pub rolled_back_from: Mutex<Option<String>>,
    /// Signalled when a command result is ready, so a held sync is cut short
    /// and the result reaches the cloud at once.
    pub results_ready: Notify,
}

impl Shared {
    pub fn new(state: StateDir, cloud: Cloud, buffer: Buffer, machine: MachineInfo) -> Self {
        Self {
            state,
            buffer,
            cloud,
            machine,
            started: Instant::now(),
            config: RwLock::new(None),
            devices: RwLock::new(HashMap::new()),
            statuses: RwLock::new(HashMap::new()),
            push_allow: RwLock::new(HashMap::new()),
            listener: RwLock::new(None),
            successful_syncs: AtomicU64::new(0),
            results_ready: Notify::new(),
            rolled_back_from: Mutex::new(None),
        }
    }

    /// The driver of a managed device.
    pub async fn device(&self, id: &str) -> Option<Arc<dyn Driver>> {
        self.devices.read().await.get(id).map(|s| s.driver.clone())
    }

    /// Ask a device's worker to run a catch-up now.
    pub async fn nudge(&self, id: &str) {
        if let Some(slot) = self.devices.read().await.get(id) {
            slot.nudge.notify_one();
        }
    }

    /// Current listen port: the config's, or the default before it arrives.
    pub async fn listen_port(&self) -> u16 {
        self.config
            .read()
            .await
            .as_ref()
            .map(|c| c.listen_port)
            .unwrap_or(DEFAULT_LISTEN_PORT)
    }

    /// Mutate one device's health record, creating it on first use.
    pub async fn update_status(&self, id: &str, f: impl FnOnce(&mut DeviceStatus)) {
        let mut statuses = self.statuses.write().await;
        f(statuses.entry(id.to_string()).or_insert_with(|| DeviceStatus {
            device_id: id.to_string(),
            online: false,
            delivery: DeliveryState::Offline,
            last_event_at: None,
            last_serial: None,
            clock_drift_seconds: None,
            firmware: None,
            users: None,
            users_capacity: None,
            cards: None,
            fingerprints: None,
            work_status: Value::Null,
            last_error: None,
        }));
    }

    pub fn note_sync_success(&self) {
        self.successful_syncs.fetch_add(1, Ordering::Relaxed);
    }
}

/// Resolve a device `host` to its IP addresses (literal or DNS).
pub async fn resolve_ips(host: &str) -> Vec<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![ip];
    }
    tokio::net::lookup_host((host, 0))
        .await
        .map(|addrs| addrs.map(|a| a.ip()).collect())
        .unwrap_or_default()
}

/// Best-effort first private IPv4 of the device host — used for allowlisting
/// pushes when DNS names are configured.
pub fn first_ipv4(host: &str) -> Option<Ipv4Addr> {
    host.parse::<Ipv4Addr>().ok()
}
