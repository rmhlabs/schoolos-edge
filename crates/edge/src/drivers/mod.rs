//! Terminal drivers. A driver is one protocol family; it reports
//! capabilities, reads events, moves people and credentials, and controls the
//! door and clock. Anything a driver cannot do returns
//! [`DriverError::Unsupported`]; nothing above the driver knows the vendor.

pub mod dahua_cgi;
pub mod hikvision;
pub mod isapi_client;
pub mod unsupported;
pub mod zkteco_push;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use edge_protocol::{
    Capabilities, Card, CommandStatus, DeviceConfig, DoorAction, DriverKind, Fingerprint, TerminalEvent, UserSpec,
};
use serde_json::Value;
use thiserror::Error;

pub use hikvision::HikvisionIsapi;

/// What a terminal says about itself (`/ISAPI/System/deviceInfo` and kin).
#[derive(Clone, Debug, Default)]
pub struct DeviceFacts {
    pub vendor: String,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub mac: Option<String>,
}

/// A capability document set plus the normalised model.
#[derive(Clone, Debug, Default)]
pub struct CapabilityProbe {
    pub capabilities: Capabilities,
    /// The vendor's own documents, verbatim, keyed by endpoint.
    pub raw: Value,
}

/// Credential counts shown on the health page.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeviceCounts {
    pub users: Option<u32>,
    pub users_capacity: Option<u32>,
    pub cards: Option<u32>,
    pub fingerprints: Option<u32>,
}

/// The terminal's wall clock, as it reported it.
#[derive(Clone, Debug)]
pub struct DeviceTime {
    /// RFC 3339 with offset, when the terminal gave one.
    pub rfc3339: Option<String>,
    /// Seconds the terminal is ahead of Edge.
    pub drift_seconds: Option<i64>,
    pub timezone_note: Option<String>,
}

/// Result of asking a terminal to scan a finger.
#[derive(Clone, Debug)]
pub struct CapturedFingerprint {
    /// Base64 template in the driver's format.
    pub template: String,
    pub quality: Option<u32>,
}

/// What a pushed payload turned into.
#[derive(Clone, Debug, Default)]
pub struct PushOutcome {
    pub events: Vec<TerminalEvent>,
    /// A keep-alive POST with no events — still proof of life.
    pub heartbeat: bool,
}

#[derive(Debug, Error)]
pub enum DriverError {
    /// The driver (or this Edge build) cannot do it.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// The terminal is unreachable.
    #[error("offline: {0}")]
    Offline(String),
    /// The terminal answered with an error.
    #[error("device error {status}: {message}")]
    Protocol { status: u16, message: String },
    /// The terminal did not answer in time.
    #[error("timeout: {0}")]
    Timeout(String),
    /// The answer could not be understood.
    #[error("bad response: {0}")]
    BadResponse(String),
    /// Credentials were rejected.
    #[error("authentication failed")]
    Auth,
    #[error("{0}")]
    Other(String),
}

impl DriverError {
    pub fn unsupported(what: impl Into<String>) -> Self {
        DriverError::Unsupported(what.into())
    }

    /// The command status a failure maps to.
    pub fn command_status(&self) -> CommandStatus {
        match self {
            DriverError::Unsupported(_) => CommandStatus::Unsupported,
            _ => CommandStatus::Failed,
        }
    }
}

#[async_trait]
pub trait Driver: Send + Sync {
    fn kind(&self) -> DriverKind;

    /// Model, serial, firmware — used to decide if capabilities changed.
    async fn device_facts(&self) -> Result<DeviceFacts, DriverError>;

    /// The vendor's capability documents mapped to the normalised model.
    async fn capabilities(&self) -> Result<CapabilityProbe, DriverError>;

    /// Events with serial > `after_serial`, ascending, at most `limit`.
    async fn read_events(&self, after_serial: u64, limit: u32) -> Result<Vec<TerminalEvent>, DriverError> {
        let _ = (after_serial, limit);
        Err(DriverError::unsupported("event search"))
    }

    /// Events in a local-time window, ISO `from`/`to` (device timezone).
    async fn read_events_window(&self, from: &str, to: &str, limit: u32) -> Result<Vec<TerminalEvent>, DriverError> {
        let _ = (from, to, limit);
        Err(DriverError::unsupported("time-window event search"))
    }

    /// Every user on the terminal, with cards and fingerprint slots.
    async fn read_directory(&self, include_templates: bool) -> Result<Vec<edge_protocol::DeviceUser>, DriverError> {
        let _ = include_templates;
        Err(DriverError::unsupported("directory"))
    }

    async fn upsert_user(&self, user: &UserSpec) -> Result<(), DriverError> {
        let _ = user;
        Err(DriverError::unsupported("users"))
    }

    async fn delete_user(&self, device_user_id: &str) -> Result<(), DriverError> {
        let _ = device_user_id;
        Err(DriverError::unsupported("users"))
    }

    async fn set_card(&self, device_user_id: &str, card: &Card) -> Result<(), DriverError> {
        let _ = (device_user_id, card);
        Err(DriverError::unsupported("cards"))
    }

    async fn delete_card(&self, card_number: &str) -> Result<(), DriverError> {
        let _ = card_number;
        Err(DriverError::unsupported("cards"))
    }

    /// Wait for the next card tapped; returns the card number.
    async fn capture_card(&self, timeout: Duration) -> Result<String, DriverError> {
        let _ = timeout;
        Err(DriverError::unsupported("card capture"))
    }

    /// Ask the person to place finger `finger` (1–10); returns the template.
    async fn capture_fingerprint(&self, finger: u8, timeout: Duration) -> Result<CapturedFingerprint, DriverError> {
        let _ = (finger, timeout);
        Err(DriverError::unsupported("fingerprint capture"))
    }

    async fn set_fingerprint(&self, device_user_id: &str, fingerprint: &Fingerprint) -> Result<(), DriverError> {
        let _ = (device_user_id, fingerprint);
        Err(DriverError::unsupported("fingerprints"))
    }

    /// Delete the given finger slots, or all of them when empty.
    async fn delete_fingerprints(&self, device_user_id: &str, fingers: &[u8]) -> Result<(), DriverError> {
        let _ = (device_user_id, fingers);
        Err(DriverError::unsupported("fingerprints"))
    }

    async fn door(&self, door: u32, action: DoorAction) -> Result<(), DriverError> {
        let _ = (door, action);
        Err(DriverError::unsupported("door control"))
    }

    async fn get_time(&self) -> Result<DeviceTime, DriverError> {
        Err(DriverError::unsupported("time"))
    }

    /// Set the terminal clock to Edge's now, in the device timezone.
    async fn set_time(&self) -> Result<(), DriverError> {
        Err(DriverError::unsupported("time"))
    }

    /// Point the terminal's NTP client at `server`.
    async fn configure_ntp(&self, server: &str) -> Result<(), DriverError> {
        let _ = server;
        Err(DriverError::unsupported("ntp"))
    }

    /// Point the terminal's HTTP push at `http://ip:port/path`.
    async fn configure_push(&self, ip: std::net::Ipv4Addr, port: u16, path: &str) -> Result<(), DriverError> {
        let _ = (ip, port, path);
        Err(DriverError::unsupported("push"))
    }

    async fn reboot(&self) -> Result<(), DriverError> {
        Err(DriverError::unsupported("reboot"))
    }

    /// Lock, door contact, tamper and similar live states.
    async fn work_status(&self) -> Result<Value, DriverError> {
        Err(DriverError::unsupported("work status"))
    }

    /// Users, cards and fingerprints currently stored.
    async fn counts(&self) -> Result<DeviceCounts, DriverError> {
        Err(DriverError::unsupported("counts"))
    }

    /// Highest event serial the terminal has issued, when it knows.
    async fn event_total(&self) -> Result<u64, DriverError> {
        Err(DriverError::unsupported("event count"))
    }

    /// Parse one pushed payload body (already JSON). Not async.
    fn parse_push(&self, body: &[u8]) -> Result<PushOutcome, DriverError> {
        let _ = body;
        Err(DriverError::unsupported("push"))
    }
}

/// Build the driver for one configured device. `DriverKind::Unknown` yields a
/// driver that reports the device offline with an "update Edge" message.
pub fn build(config: &DeviceConfig) -> Arc<dyn Driver> {
    match config.driver {
        DriverKind::HikvisionIsapi => Arc::new(HikvisionIsapi::new(config)),
        DriverKind::ZktecoPush => Arc::new(zkteco_push::ZktecoPush::new(config)),
        DriverKind::DahuaCgi => Arc::new(dahua_cgi::DahuaCgi::new(config)),
        DriverKind::Unknown => Arc::new(unsupported::UnknownDriver::new(config)),
    }
}
