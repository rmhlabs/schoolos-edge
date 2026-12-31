//! The wire contract between **SchoolOS Edge** (the connector running on a
//! school's LAN) and the SchoolOS cloud (`devices` module).
//!
//! Both sides depend on this crate, so a field renamed here is renamed on both
//! ends at compile time. Everything is plain serde data: no framework types.
//!
//! # Transport
//!
//! Edge only ever connects **out**. All calls are HTTPS to the `api.` surface,
//! under [`paths::PREFIX`], with `Authorization: Bearer <edge token>` once
//! paired. The cloud never connects to the school.
//!
//! - [`paths::PAIR`]: exchange a one-time pairing code for an edge token.
//! - [`paths::SYNC`]: the long-poll heartbeat. Edge reports its status and
//!   finished commands; the cloud answers with commands to run, holding the
//!   request open up to [`SyncRequest::wait_seconds`] when it has none.
//! - [`paths::CONFIG`]: the full configuration, fetched whenever
//!   [`SyncResponse::config_version`] differs from the one Edge holds.
//! - [`paths::EVENTS`]: batches of normalised terminal events (punches, door,
//!   alarm, operation). Idempotent by `(device, serial)`.
//! - [`paths::CAPABILITIES`], [`paths::DIRECTORY`], [`paths::DISCOVERED`]:
//!   reports.
//! - [`paths::UPDATE`]: the release Edge should run.
//!
//! # Times
//!
//! All timestamps are RFC 3339 strings **with an offset**. Terminals that
//! report wall-clock time without an offset are interpreted by Edge in the
//! device's configured timezone ([`DeviceConfig::timezone`]); Edge also keeps
//! the terminal's raw string in [`TerminalEvent::device_time`].
//!
//! # Versioning
//!
//! [`PROTOCOL_VERSION`] is sent on every request as the `X-Edge-Protocol`
//! header. Additive changes (new optional fields, new enum variants guarded by
//! `#[serde(other)]`) keep the version; anything else bumps it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Sent as `X-Edge-Protocol` on every request.
pub const PROTOCOL_VERSION: u32 = 1;

/// The request header carrying [`PROTOCOL_VERSION`].
pub const PROTOCOL_HEADER: &str = "x-edge-protocol";

/// Prefix of edge tokens (`soe_…`), so they are recognisable in logs and
/// never confused with user (`sot_…`) or device (`sod_…`) tokens.
pub const TOKEN_PREFIX: &str = "soe_";

/// Endpoint paths, relative to the `api.` host.
pub mod paths {
    pub const PREFIX: &str = "/api/v1/edge";
    pub const PAIR: &str = "/api/v1/edge/pair";
    pub const SYNC: &str = "/api/v1/edge/sync";
    pub const CONFIG: &str = "/api/v1/edge/config";
    pub const EVENTS: &str = "/api/v1/edge/events";
    pub const CAPABILITIES: &str = "/api/v1/edge/capabilities";
    pub const DIRECTORY: &str = "/api/v1/edge/directory";
    pub const DISCOVERED: &str = "/api/v1/edge/discovered";
    pub const UPDATE: &str = "/api/v1/edge/update";
}

// ---------------------------------------------------------------------------
// Identity of the machine Edge runs on
// ---------------------------------------------------------------------------

/// Facts about the host and the running Edge build.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MachineInfo {
    pub hostname: String,
    /// `windows`, `linux`, `macos`.
    pub os: String,
    /// `x86_64`, `aarch64`.
    pub arch: String,
    /// Semver of the running Edge binary.
    pub edge_version: String,
    /// LAN IPv4 addresses of the host; the first is the one terminals push to.
    #[serde(default)]
    pub lan_addresses: Vec<String>,
}

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

/// `POST` [`paths::PAIR`], unauthenticated. The code is shown once in the
/// portal, expires after a few minutes and works once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairRequest {
    pub code: String,
    pub machine: MachineInfo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairResponse {
    /// The edge's public id.
    pub edge_id: String,
    /// The edge's secret (`soe_…`). Shown only in this response; store it in
    /// the OS secret store or a file readable only by the service account.
    pub token: String,
    /// The school and campus the edge was paired to, for display.
    pub tenant_name: String,
    pub campus_name: String,
}

// ---------------------------------------------------------------------------
// Sync (heartbeat + command delivery)
// ---------------------------------------------------------------------------

/// `POST` [`paths::SYNC`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncRequest {
    pub machine: MachineInfo,
    /// The configuration version Edge is running.
    pub config_version: u64,
    pub status: EdgeStatus,
    /// Commands finished since the last sync. The cloud acknowledges by not
    /// sending them again; Edge drops a result once a sync carrying it
    /// succeeded.
    #[serde(default)]
    pub results: Vec<CommandResult>,
    /// How long the cloud may hold the request when it has nothing to send.
    /// The cloud caps it (25 s); `0` answers immediately.
    #[serde(default)]
    pub wait_seconds: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncResponse {
    /// When this differs from the edge's, it fetches [`paths::CONFIG`].
    pub config_version: u64,
    /// Commands to run, oldest first. A command is re-sent until its result
    /// arrives or it expires, so Edge must treat [`Command::id`] as an
    /// idempotency key.
    #[serde(default)]
    pub commands: Vec<Command>,
    /// The cloud's clock, so Edge can report its own drift.
    pub server_time: String,
}

/// Edge health, sent on every sync.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EdgeStatus {
    /// Seconds since the Edge process started.
    pub uptime_seconds: u64,
    /// Events waiting in the local buffer, not yet accepted by the cloud.
    pub buffered_events: u64,
    /// The oldest buffered event's time, when any.
    pub oldest_buffered_at: Option<String>,
    /// Set once after an update: the version Edge rolled back from.
    pub rolled_back_from: Option<String>,
    #[serde(default)]
    pub devices: Vec<DeviceStatus>,
}

/// One terminal's health as Edge sees it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceStatus {
    pub device_id: String,
    pub online: bool,
    /// How events currently arrive.
    pub delivery: DeliveryState,
    pub last_event_at: Option<String>,
    /// Highest event serial read from the terminal.
    pub last_serial: Option<u64>,
    /// Terminal clock minus Edge clock, in seconds. Positive: terminal ahead.
    pub clock_drift_seconds: Option<i64>,
    pub firmware: Option<String>,
    pub users: Option<u32>,
    pub users_capacity: Option<u32>,
    pub cards: Option<u32>,
    pub fingerprints: Option<u32>,
    /// Door, lock, tamper and similar live states, vendor-neutral keys.
    #[serde(default)]
    pub work_status: Value,
    pub last_error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// The terminal pushes events to Edge as they happen.
    Push,
    /// The terminal streams events over a held connection.
    Stream,
    /// Edge polls the terminal by serial cursor.
    Poll,
    /// The terminal is unreachable.
    Offline,
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// `GET` [`paths::CONFIG`]: everything Edge needs to run. Replaces the
/// previous configuration entirely.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EdgeConfig {
    pub version: u64,
    pub edge_id: String,
    pub name: String,
    /// Release channel: `stable` or `beta`.
    pub channel: String,
    /// TCP port Edge listens on for terminal pushes on the LAN.
    pub listen_port: u16,
    /// How often a serial catch-up runs even while pushes arrive.
    pub catch_up_seconds: u32,
    /// How often terminal status (work status, counts, clock) is read.
    pub status_seconds: u32,
    /// Sync the terminals' clocks to Edge's when drift exceeds this.
    pub max_clock_drift_seconds: u32,
    pub devices: Vec<DeviceConfig>,
}

/// One terminal Edge manages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceConfig {
    /// The device's public id in SchoolOS.
    pub id: String,
    pub name: String,
    /// Which driver speaks to it.
    pub driver: DriverKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub https: bool,
    pub username: Option<String>,
    /// Sent over TLS only; stored encrypted at rest on both sides.
    pub password: Option<String>,
    /// IANA timezone the terminal's wall clock runs in (`Asia/Karachi`).
    pub timezone: String,
    /// Resume reading events after this serial.
    pub event_cursor: Option<u64>,
    /// Model-specific workarounds the cloud matched to this terminal.
    #[serde(default)]
    pub quirks: Quirks,
    /// Driver options not covered above.
    #[serde(default)]
    pub options: Value,
    /// `false` keeps the device configured but idle.
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    /// Hikvision access-control terminals over ISAPI (HTTP + digest auth).
    HikvisionIsapi,
    /// ZKTeco over the PUSH/ADMS protocol.
    ZktecoPush,
    /// Dahua access control over its HTTP CGI API.
    DahuaCgi,
    /// A driver this Edge build does not know; it reports the device offline
    /// with an "update Edge" error instead of failing.
    #[serde(other)]
    Unknown,
}

/// Workarounds for a vendor, model and firmware, decided in the cloud and
/// shipped in config so they can change without an Edge release.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Quirks {
    /// Event minor codes that count as attendance (Hikvision `[38]` on
    /// DS-K1T804AMF). Empty: the driver's defaults.
    #[serde(default)]
    pub attendance_minors: Vec<u32>,
    /// The firmware rejects time-bounded event searches: read by serial only.
    #[serde(default)]
    pub serial_search_only: bool,
    /// Largest page the terminal accepts for event searches.
    pub event_page_size: Option<u32>,
    /// Largest page the terminal accepts for user searches.
    pub user_page_size: Option<u32>,
    /// The terminal can push to an HTTP host on the LAN (IPv4 only).
    #[serde(default)]
    pub lan_push: bool,
    /// Anything else, driver-interpreted.
    #[serde(default)]
    pub extra: Value,
}

// ---------------------------------------------------------------------------
// Capabilities
// ---------------------------------------------------------------------------

/// `POST` [`paths::CAPABILITIES`]: what a terminal is and can do. Sent after
/// pairing a device, after a firmware change, and on `RefreshCapabilities`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityReport {
    pub device_id: String,
    pub vendor: String,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub mac: Option<String>,
    pub capabilities: Capabilities,
    /// The vendor's own capability documents, verbatim, keyed by endpoint.
    #[serde(default)]
    pub raw: Value,
}

/// The vendor-neutral capability model. The portal shows only what is
/// present here.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub users: Option<UserCaps>,
    pub cards: Option<CardCaps>,
    pub fingerprints: Option<FingerprintCaps>,
    pub faces: Option<FaceCaps>,
    pub pin: Option<PinCaps>,
    /// Verify modes the terminal accepts.
    #[serde(default)]
    pub verify_modes: Vec<VerifyMode>,
    /// Attendance statuses the terminal can attach to a punch.
    #[serde(default)]
    pub attendance_statuses: Vec<AttendanceStatus>,
    pub events: EventCaps,
    pub doors: Option<DoorCaps>,
    /// Week/holiday plans for user rights, verify modes and door states.
    #[serde(default)]
    pub plans: bool,
    pub time: TimeCaps,
    pub maintenance: MaintenanceCaps,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserCaps {
    pub max_users: u32,
    pub max_employee_no_len: u32,
    pub max_name_len: u32,
    /// Validity window per user.
    pub validity: bool,
    #[serde(default)]
    pub user_types: Vec<UserType>,
    /// Users per search page.
    pub page_size: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardCaps {
    pub max_cards: u32,
    pub max_card_no_len: u32,
    #[serde(default)]
    pub card_types: Vec<CredentialType>,
    /// The terminal can read the next card tapped and report its number.
    pub remote_capture: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FingerprintCaps {
    pub max_per_user: u32,
    #[serde(default)]
    pub finger_types: Vec<CredentialType>,
    /// The terminal can scan a finger on request and return the template.
    pub remote_capture: bool,
    /// Templates can be read from the terminal.
    pub download: bool,
    /// Templates can be written to the terminal.
    pub upload: bool,
    /// Vendor template format, so templates only go to compatible terminals.
    pub template_format: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FaceCaps {
    pub max_faces: u32,
    pub remote_capture: bool,
    pub upload: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinCaps {
    pub max_len: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EventCaps {
    /// Events can be searched by serial number.
    pub serial_search: bool,
    /// Events can be searched by time range.
    pub time_search: bool,
    /// Events per search page.
    pub page_size: u32,
    /// The terminal can push events to a LAN HTTP host.
    pub lan_push: bool,
    /// The terminal can hold an event stream open.
    pub stream: bool,
    /// The terminal can register with a cloud server itself (Hikvision ISUP,
    /// ZKTeco ADMS).
    pub cloud_register: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DoorCaps {
    pub doors: u32,
    #[serde(default)]
    pub actions: Vec<DoorAction>,
    /// Door-state schedules (always open during a window).
    pub schedules: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TimeCaps {
    pub read: bool,
    pub set: bool,
    pub ntp: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MaintenanceCaps {
    pub reboot: bool,
    pub factory_reset: bool,
    pub work_status: bool,
    pub firmware_upgrade: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyMode {
    Card,
    Fingerprint,
    Face,
    CardOrFingerprint,
    CardAndFingerprint,
    CardAndPin,
    FingerprintAndPin,
    CardAndFingerprintAndPin,
    CardOrFingerprintOrPin,
    FaceOrCard,
    FaceOrFingerprint,
    FaceAndCard,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttendanceStatus {
    CheckIn,
    CheckOut,
    BreakOut,
    BreakIn,
    OvertimeIn,
    OvertimeOut,
    #[serde(other)]
    Undefined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserType {
    Normal,
    Visitor,
    Blocklist,
    #[serde(other)]
    Other,
}

/// The role of a card or fingerprint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialType {
    #[default]
    Normal,
    /// Opens the door but raises a silent alarm (Hikvision `hijack`).
    Duress,
    /// Bypasses plans and anti-passback.
    Super,
    Patrol,
    /// Revokes a door's "always open" state.
    Dismissing,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoorAction {
    Open,
    Close,
    AlwaysOpen,
    AlwaysClosed,
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// `POST` [`paths::EVENTS`]: a batch from one terminal, ascending by serial.
/// At most 500 events per batch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventBatch {
    pub device_id: String,
    pub events: Vec<TerminalEvent>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventBatchResponse {
    /// Events newly stored.
    pub accepted: u32,
    /// Events already stored before (same device and serial); not an error.
    pub duplicates: u32,
    /// The highest serial the cloud now holds for this device. Edge may drop
    /// every buffered event at or below it and resume reading after it.
    pub cursor: Option<u64>,
}

/// One normalised event from a terminal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalEvent {
    /// The terminal's own event serial; unique and increasing per terminal.
    pub serial: u64,
    /// When it happened, RFC 3339 with offset.
    pub occurred_at: String,
    /// The terminal's raw time string, when it differed in form.
    pub device_time: Option<String>,
    pub kind: EventKind,
    /// The person's id on the terminal (Hikvision `employeeNo`).
    pub device_user_id: Option<String>,
    pub card_number: Option<String>,
    pub verification: Option<Verification>,
    pub attendance_status: Option<AttendanceStatus>,
    pub door: Option<u32>,
    /// Vendor event codes (Hikvision major/minor).
    pub major: Option<u32>,
    pub minor: Option<u32>,
    /// How Edge got it: pushed, streamed or polled.
    pub source: EventSource,
    /// The vendor's event, verbatim.
    #[serde(default)]
    pub raw: Value,
}

/// What kind of event this is, vendor-neutral. Attendance reads
/// `AccessGranted` events from attendance-capable terminals as punches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A person verified successfully: a punch.
    AccessGranted,
    /// Verification failed (unknown card, finger mismatch, outside plan,
    /// expired, blocklisted).
    AccessDenied,
    /// A duress card or finger was used.
    Duress,
    DoorOpened,
    DoorClosed,
    /// Door held open past its limit.
    DoorHeldOpen,
    /// Door opened without a valid verification.
    DoorForced,
    ExitButton,
    RemoteDoorAction,
    Tamper,
    /// Someone signed in on the terminal or changed its settings.
    Operation,
    /// Network, power, storage and similar faults.
    Fault,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    Fingerprint,
    Face,
    Card,
    Pin,
    Password,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    Push,
    Stream,
    Poll,
}

// ---------------------------------------------------------------------------
// Directory
// ---------------------------------------------------------------------------

/// `POST` [`paths::DIRECTORY`]: the people on a terminal, in pages. The cloud
/// replaces its snapshot of the device's directory when `last_page` arrives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DirectoryPage {
    pub device_id: String,
    /// Groups the pages of one read; a new read starts a new snapshot.
    pub snapshot_id: String,
    pub page: u32,
    pub last_page: bool,
    pub users: Vec<DeviceUser>,
}

/// A person as stored on a terminal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceUser {
    pub device_user_id: String,
    pub name: Option<String>,
    pub user_type: Option<UserType>,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    pub verify_mode: Option<VerifyMode>,
    #[serde(default)]
    pub cards: Vec<Card>,
    /// Fingerprint slots enrolled. Templates are included only when the read
    /// asked for them.
    #[serde(default)]
    pub fingerprints: Vec<Fingerprint>,
    #[serde(default)]
    pub has_face: bool,
    #[serde(default)]
    pub has_pin: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub number: String,
    #[serde(default)]
    pub card_type: CredentialType,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fingerprint {
    /// Finger slot, 1–10.
    pub finger: u8,
    #[serde(default)]
    pub finger_type: CredentialType,
    /// Base64 template in [`FingerprintCaps::template_format`].
    pub template: Option<String>,
}

// ---------------------------------------------------------------------------
// LAN discovery
// ---------------------------------------------------------------------------

/// `POST` [`paths::DISCOVERED`]: terminals found on the LAN by a `Discover`
/// command. The portal offers them for adding.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryReport {
    pub found: Vec<DiscoveredTerminal>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredTerminal {
    pub vendor: String,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub mac: Option<String>,
    pub ip: String,
    pub http_port: Option<u16>,
    /// The driver Edge would use for it.
    pub driver: DriverKind,
    /// Hikvision SADP reports whether the device was ever activated.
    pub activated: Option<bool>,
    /// How it was found: `sadp`, `onvif`, `zk_udp`, `mdns`, `probe`.
    pub method: String,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Work the cloud asks Edge to do. Delivered by [`SyncResponse::commands`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Command {
    /// Idempotency key: Edge runs a command id at most once and re-sends its
    /// stored result if the cloud asks again.
    pub id: String,
    /// The target device, for device commands; `None` for edge commands.
    pub device_id: Option<String>,
    /// Edge gives up and reports `Expired` after this time.
    pub expires_at: String,
    pub action: Action,
}

/// What to do. Device commands need [`Command::device_id`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    // -- edge -------------------------------------------------------------
    /// Scan the LAN for terminals and post a [`DiscoveryReport`].
    Discover {
        timeout_seconds: u32,
    },
    /// Check [`paths::UPDATE`] now instead of waiting for the schedule.
    CheckUpdate,
    /// Collect recent logs and diagnostics into the result.
    CollectDiagnostics,
    /// Restart the Edge service.
    RestartEdge,

    // -- device: information ----------------------------------------------
    /// Read capabilities and post a [`CapabilityReport`].
    RefreshCapabilities,
    /// Read every user and post [`DirectoryPage`]s.
    ReadDirectory {
        include_templates: bool,
    },
    /// Read events again, by serial or time range, and post them as usual.
    ReadEvents {
        from_serial: Option<u64>,
        from: Option<String>,
        to: Option<String>,
    },

    // -- device: people ---------------------------------------------------
    /// Create or update a person on the terminal (not their credentials).
    UpsertUser {
        user: UserSpec,
    },
    /// Remove a person and all their credentials.
    DeleteUser {
        device_user_id: String,
    },
    SetCard {
        device_user_id: String,
        card: Card,
    },
    DeleteCard {
        card_number: String,
    },
    /// Wait for the next card tapped on the terminal; the result carries
    /// `{ "card_number": "…" }`.
    CaptureCard {
        timeout_seconds: u32,
    },
    /// Ask the person to place a finger; the result carries
    /// `{ "template": "<base64>", "quality": n }`. It is not stored on the
    /// terminal until a `SetFingerprint` follows.
    CaptureFingerprint {
        finger: u8,
        timeout_seconds: u32,
    },
    SetFingerprint {
        device_user_id: String,
        fingerprint: Fingerprint,
    },
    /// Delete the given finger slots, or all of them when empty.
    DeleteFingerprints {
        device_user_id: String,
        #[serde(default)]
        fingers: Vec<u8>,
    },

    // -- device: door, time, maintenance ------------------------------------
    Door {
        door: u32,
        action: DoorAction,
    },
    /// Set the terminal's clock to Edge's (in the device timezone), or turn on
    /// NTP against the given server.
    SyncTime {
        ntp_server: Option<String>,
    },
    /// Point the terminal's HTTP push at Edge's LAN listener.
    ConfigurePush,
    Reboot,

    /// An action this Edge build does not know: it answers `Unsupported`.
    #[serde(other)]
    Unknown,
}

/// A person to write to a terminal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserSpec {
    pub device_user_id: String,
    pub name: String,
    #[serde(default = "normal_user")]
    pub user_type: UserType,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    pub verify_mode: Option<VerifyMode>,
    pub pin: Option<String>,
}

fn normal_user() -> UserType {
    UserType::Normal
}

/// The outcome of one command, carried in [`SyncRequest::results`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandResult {
    pub command_id: String,
    pub status: CommandStatus,
    pub finished_at: String,
    /// Action-specific output (captured card number, template, diagnostics).
    #[serde(default)]
    pub output: Value,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Succeeded,
    Failed,
    /// The terminal or this Edge build cannot do it.
    Unsupported,
    /// Not run before [`Command::expires_at`].
    Expired,
}

// ---------------------------------------------------------------------------
// Updates
// ---------------------------------------------------------------------------

/// `GET` [`paths::UPDATE`]`?target=<os>-<arch>&version=<current>`. `204` when
/// Edge is current.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UpdateOffer {
    pub version: String,
    /// HTTPS URL of the binary (or zip on Windows).
    pub url: String,
    /// Hex SHA-256 of the file at `url`.
    pub sha256: String,
    /// Base64 Ed25519 signature over the raw SHA-256 digest bytes, made with
    /// the release key whose public half is compiled into Edge.
    pub signature: String,
    /// Release notes, for the portal.
    pub notes: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn actions_are_tagged_and_unknown_ones_degrade() {
        let action: Action = serde_json::from_value(json!({"type": "door", "door": 1, "action": "open"})).unwrap();
        assert_eq!(
            action,
            Action::Door {
                door: 1,
                action: DoorAction::Open
            }
        );

        let unknown: Action = serde_json::from_value(json!({"type": "teleport"})).unwrap();
        assert_eq!(unknown, Action::Unknown);
    }

    #[test]
    fn unknown_enum_values_from_newer_peers_do_not_fail() {
        let kind: EventKind = serde_json::from_value(json!("lift_called")).unwrap();
        assert_eq!(kind, EventKind::Other);
        let driver: DriverKind = serde_json::from_value(json!("suprema_biostar")).unwrap();
        assert_eq!(driver, DriverKind::Unknown);
    }
}
