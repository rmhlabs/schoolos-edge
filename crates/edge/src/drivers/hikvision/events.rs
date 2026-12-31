//! AcsEvent search and the vendor event → [`TerminalEvent`] mapping.
//!
//! ## The major/minor code table
//!
//! ISAPI access-control events carry `major` and `minor` (pushes call them
//! `majorEventType`/`subEventType`). Majors: `1` alarm, `2` exception,
//! `3` operation, `5` access event. The minors below come from the Hikvision
//! access-control event tables, confirmed against a DS-K1T804AMF
//! (firmware V1.4.21) whose capability doc advertises exactly these minors.
//! Anything unmapped stays [`EventKind::Other`] with the raw event kept —
//! and [`Quirks::attendance_minors`] can still force a code to
//! [`EventKind::AccessGranted`] per model/firmware.
//!
//! | Major | Minor | Meaning                        | [`EventKind`]    |
//! |-------|-------|--------------------------------|------------------|
//! | 5     | 1     | card pass                      | AccessGranted    |
//! | 5     | 2     | card + PIN pass                | AccessGranted    |
//! | 5     | 16    | multi-verify pass              | AccessGranted    |
//! | 5     | 38    | fingerprint pass               | AccessGranted    |
//! | 5     | 75    | face pass                      | AccessGranted    |
//! | 5     | 3–15  | verify failures (wrong PIN, no right, expired, unknown card, anti-passback, …) | AccessDenied |
//! | 5     | 39    | fingerprint compare fail       | AccessDenied     |
//! | 5     | 76    | face verify fail               | AccessDenied     |
//! | 5     | 104   | human-detect fail              | AccessDenied     |
//! | 5     | 21/22 | lock opened / closed           | DoorOpened/Closed|
//! | 5     | 23/25 | door held open / open timeout  | DoorHeldOpen     |
//! | 5     | 24    | door forced open               | DoorForced       |
//! | 5     | 1024  | centre platform unlock         | RemoteDoorAction |
//! | 1     | 1028  | door open timeout alarm        | DoorHeldOpen     |
//! | 1     | 1029  | door forced alarm              | DoorForced       |
//! | 1     | 1034  | duress                         | Duress           |
//! | 1     | 1030–1033,1035,1036,1039,1040 | case/reader tamper | Tamper |
//! | 3     | 1024/1025 | remote open/close          | RemoteDoorAction |
//! | 3     | other | logins, settings, plan changes | Operation        |
//! | 2     | any   | network, power, storage faults | Fault            |

use edge_protocol::{AttendanceStatus, EventKind, EventSource, TerminalEvent, UserType, Verification};
use jiff::tz::TimeZone;
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicU8, Ordering};

use super::IsapiClient;
use super::json;
use crate::drivers::DriverError;
use crate::retry;

/// `POST /ISAPI/AccessControl/AcsEvent?format=json` — the search path.
const ACS_EVENT_PATH: &str = "/ISAPI/AccessControl/AcsEvent";

/// `GET /ISAPI/AccessControl/AcsEventTotalNum` — the highest issued serial.
const ACS_EVENT_TOTAL_PATH: &str = "/ISAPI/AccessControl/AcsEventTotalNum";

/// Hard page cap so a pathological terminal cannot loop forever.
const MAX_SEARCH_PAGES: u32 = 500;

/// Parameters shared by every `AcsEvent` read.
pub struct EventSearch<'a> {
    pub client: &'a IsapiClient,
    pub tz: &'a TimeZone,
    pub page_size: u32,
    pub attendance_minors: &'a [u32],
    /// Firmware quirk: time-bounded searches are rejected, read by serial.
    pub serial_search_only: bool,
    /// The [`SearchStrategy`] that worked last, shared across reads.
    pub strategy: &'a AtomicU8,
}

/// How `AcsEvent` searches are shaped for this terminal. Firmware differs in
/// which conditions it accepts, so the driver tries them in order and keeps
/// the first that answers (stored in [`EventSearch::strategy`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SearchStrategy {
    /// Not probed yet.
    Unknown = 0,
    /// `beginSerialNo` with `major: 0, minor: 0` (all events). The ISAPI spec
    /// shape; every event kind is read.
    SerialAll = 1,
    /// `beginSerialNo` with `major: 5` (access events only).
    SerialAccess = 2,
    /// Newest first (`timeReverseOrder`) per attendance minor, paged back to
    /// the cursor. Only attendance events are read. This is the search the
    /// old PHP connector ran in production on the DS-K1T804AMF (V1.4.21).
    ReverseByMinor = 3,
}

impl SearchStrategy {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::SerialAll,
            2 => Self::SerialAccess,
            3 => Self::ReverseByMinor,
            _ => Self::Unknown,
        }
    }
}

/// Errors that mean "this search shape is not accepted", not "the terminal is
/// down": try the next strategy on these.
fn shape_rejected(error: &DriverError) -> bool {
    match error {
        DriverError::Protocol { status, .. } => (400..500).contains(status) && *status != 401,
        DriverError::BadResponse(_) | DriverError::Unsupported(_) => true,
        _ => false,
    }
}

/// Read events with `serial > after_serial`, ascending, up to `limit`.
///
/// Uses the remembered [`SearchStrategy`], or probes them in order the first
/// time. A strategy that stops working later (firmware upgrade) is forgotten
/// and the ladder runs again.
pub async fn read_events_after(
    search: &EventSearch<'_>,
    after_serial: u64,
    limit: u32,
) -> Result<Vec<TerminalEvent>, DriverError> {
    let known = SearchStrategy::from_u8(search.strategy.load(Ordering::Relaxed));
    let ladder: &[SearchStrategy] = match known {
        SearchStrategy::Unknown => &[
            SearchStrategy::SerialAll,
            SearchStrategy::SerialAccess,
            SearchStrategy::ReverseByMinor,
        ],
        SearchStrategy::SerialAll => &[SearchStrategy::SerialAll],
        SearchStrategy::SerialAccess => &[SearchStrategy::SerialAccess],
        SearchStrategy::ReverseByMinor => &[SearchStrategy::ReverseByMinor],
    };

    let mut last_error = None;
    for &strategy in ladder {
        let result = match strategy {
            SearchStrategy::SerialAll => read_by_serial(search, after_serial, limit, Some((0, 0))).await,
            SearchStrategy::SerialAccess => read_by_serial(search, after_serial, limit, Some((5, 0))).await,
            SearchStrategy::ReverseByMinor => read_reverse_by_minor(search, after_serial, limit).await,
            SearchStrategy::Unknown => unreachable!(),
        };
        match result {
            Ok(events) => {
                if known != strategy {
                    tracing::info!(?strategy, "AcsEvent search strategy selected");
                    search.strategy.store(strategy as u8, Ordering::Relaxed);
                }
                return Ok(events);
            }
            Err(error) if shape_rejected(&error) => {
                tracing::debug!(?strategy, %error, "AcsEvent search shape rejected");
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }

    // A remembered strategy stopped working: probe again next time.
    search.strategy.store(SearchStrategy::Unknown as u8, Ordering::Relaxed);
    Err(last_error.unwrap_or_else(|| DriverError::Unsupported("no AcsEvent search shape accepted".into())))
}

async fn read_by_serial(
    search: &EventSearch<'_>,
    after_serial: u64,
    limit: u32,
    major_minor: Option<(u32, u32)>,
) -> Result<Vec<TerminalEvent>, DriverError> {
    let search_id = retry::rand_hex(16);
    let mut position = 0u32;
    let mut events = Vec::new();

    for _ in 0..MAX_SEARCH_PAGES {
        let mut cond = Map::new();
        cond.insert("searchID".into(), Value::String(search_id.clone()));
        cond.insert("searchResultPosition".into(), position.into());
        cond.insert("maxResults".into(), search.page_size.into());
        if let Some((major, minor)) = major_minor {
            cond.insert("major".into(), major.into());
            cond.insert("minor".into(), minor.into());
        }
        cond.insert("beginSerialNo".into(), (after_serial + 1).into());
        let body = serde_json::json!({ "AcsEventCond": cond });

        let response = search.client.post_json(ACS_EVENT_PATH, body).await?;
        let result = json::block(&response, "AcsEvent");
        let rows = json::list(json::get(result, "InfoList"));

        let mut page_serials = 0usize;
        for row in &rows {
            if let Some(event) = normalize(row, search.tz, EventSource::Poll, search.attendance_minors)
                && event.serial > after_serial
            {
                events.push(event);
            }
            page_serials += 1;
        }
        position += page_serials as u32;

        if events.len() as u32 >= limit
            || page_serials == 0
            || !has_more(result, position, page_serials, search.page_size)
        {
            break;
        }
    }
    events.sort_by_key(|e| e.serial);
    events.truncate(limit as usize);
    Ok(events)
}

/// Newest-first search per attendance minor, stopping at the cursor. Returns
/// ascending events, deduplicated by serial.
async fn read_reverse_by_minor(
    search: &EventSearch<'_>,
    after_serial: u64,
    limit: u32,
) -> Result<Vec<TerminalEvent>, DriverError> {
    let mut events: Vec<TerminalEvent> = Vec::new();
    let mut any_ok = false;
    let mut last_error = None;

    for &minor in search.attendance_minors {
        let search_id = retry::rand_hex(16);
        let mut position = 0u32;
        let mut pages = 0u32;
        loop {
            let body = serde_json::json!({
                "AcsEventCond": {
                    "searchID": search_id,
                    "searchResultPosition": position,
                    "maxResults": search.page_size,
                    "major": 5,
                    "minor": minor,
                    "timeReverseOrder": true,
                }
            });
            let response = match search.client.post_json(ACS_EVENT_PATH, body).await {
                Ok(response) => response,
                Err(error) if shape_rejected(&error) => {
                    last_error = Some(error);
                    break;
                }
                Err(error) => return Err(error),
            };
            any_ok = true;
            let result = json::block(&response, "AcsEvent");
            let rows = json::list(json::get(result, "InfoList"));
            let mut reached_cursor = false;
            for row in &rows {
                if let Some(event) = normalize(row, search.tz, EventSource::Poll, search.attendance_minors) {
                    if event.serial <= after_serial {
                        reached_cursor = true;
                    } else {
                        events.push(event);
                    }
                }
            }
            position += rows.len() as u32;
            pages += 1;
            if rows.is_empty()
                || reached_cursor
                || pages >= MAX_SEARCH_PAGES
                || !has_more(result, position, rows.len(), search.page_size)
            {
                break;
            }
        }
    }

    if !any_ok {
        return Err(last_error.unwrap_or_else(|| DriverError::Unsupported("no attendance minors configured".into())));
    }
    events.sort_by_key(|e| e.serial);
    events.dedup_by_key(|e| e.serial);
    // Oldest first: the uploader advances the cursor as it goes, so a long
    // backlog is drained over several calls.
    events.truncate(limit as usize);
    Ok(events)
}

/// Read events inside a local-time window (`YYYY-MM-DDTHH:MM:SS` strings the
/// terminal understands), at most `limit`. Firmware with the
/// `serial_search_only` quirk gets a serial-scan bounded by `limit` instead,
/// filtered client-side by `from`/`to` (still in device-local wall time).
pub async fn read_events_window(
    search: &EventSearch<'_>,
    from: &str,
    to: &str,
    limit: u32,
) -> Result<Vec<TerminalEvent>, DriverError> {
    if search.serial_search_only {
        // The firmware rejects time-bounded searches: scan serials from the
        // top and keep rows inside the window. Bounded to `limit` matches.
        let mut out = Vec::new();
        let mut cursor = 0u64;
        for _ in 0..MAX_SEARCH_PAGES {
            let page = read_events_after(search, cursor, search.page_size).await?;
            if page.is_empty() {
                break;
            }
            cursor = page.iter().map(|e| e.serial).max().unwrap_or(cursor);
            for event in page {
                if event_occurs_between(&event, from, to) {
                    out.push(event);
                }
            }
            if out.len() as u32 >= limit {
                break;
            }
        }
        out.truncate(limit as usize);
        return Ok(out);
    }

    let search_id = retry::rand_hex(16);
    let mut position = 0u32;
    let mut events = Vec::new();
    for _ in 0..MAX_SEARCH_PAGES {
        let body = serde_json::json!({
            "AcsEventCond": {
                "searchID": search_id,
                "searchResultPosition": position,
                "maxResults": search.page_size,
                "startTime": from,
                "endTime": to,
            }
        });
        let response = search.client.post_json(ACS_EVENT_PATH, body).await?;
        let result = json::block(&response, "AcsEvent");
        let rows = json::list(json::get(result, "InfoList"));
        for row in &rows {
            if let Some(event) = normalize(row, search.tz, EventSource::Poll, search.attendance_minors) {
                events.push(event);
            }
        }
        position += rows.len() as u32;
        if rows.is_empty() || events.len() as u32 >= limit || !has_more(result, position, rows.len(), search.page_size)
        {
            break;
        }
    }
    events.truncate(limit as usize);
    Ok(events)
}

/// `GET …/AcsEventTotalNum` → `totalNum` (≈ highest issued serial).
pub async fn event_total(client: &IsapiClient) -> Result<u64, DriverError> {
    let response = client.get_json(ACS_EVENT_TOTAL_PATH).await?;
    let body = json::get(&response, "AcsEventTotalNum").unwrap_or(&response);
    json::i(body, &["totalNum", "total", "num"])
        .map(|n| n.max(0) as u64)
        .ok_or_else(|| DriverError::BadResponse("AcsEventTotalNum had no totalNum".into()))
}

fn has_more(result: &Value, position: u32, returned: usize, page_size: u32) -> bool {
    let status = json::s(result, &["responseStatusStrg", "responseStatus", "statusString"])
        .unwrap_or_default()
        .to_ascii_uppercase();
    match status.as_str() {
        "MORE" => return true,
        "OK" | "DONE" | "NO MATCH" | "NOMATCH" => return false,
        _ => {}
    }
    if let Some(total) = json::i(result, &["totalMatches", "totalNum", "total"]) {
        return (position as i64) < total;
    }
    returned as u32 >= page_size
}

/// Compare `occurred_at` (RFC 3339) with device-local `from`/`to` strings.
/// The stored timestamp carries an offset; the window bounds are naive local —
/// compare on the wall-clock portion (`YYYY-MM-DDTHH:MM:SS`), which is the
/// device's own frame.
fn event_occurs_between(event: &TerminalEvent, from: &str, to: &str) -> bool {
    let wall = event.device_time.as_deref().unwrap_or(&event.occurred_at);
    let wall = wall.replace(' ', "T");
    let wall = wall.get(..19).unwrap_or(&wall);
    let from = from.replace(' ', "T");
    let to = to.replace(' ', "T");
    wall >= from.get(..19).unwrap_or(&from) && wall <= to.get(..19).unwrap_or(&to)
}

/// Normalize one `AcsEvent`/`AccessControllerEvent` record.
///
/// `None` when the record is not an access event at all (pushes also carry
/// heartbeats and non-access types).
pub fn normalize(row: &Value, tz: &TimeZone, source: EventSource, attendance_minors: &[u32]) -> Option<TerminalEvent> {
    // Pushes nest the real fields under `AccessControllerEvent`.
    let merged = match json::get(row, "AccessControllerEvent") {
        Some(inner) if inner.is_object() => {
            let mut flat = row.as_object().cloned().unwrap_or_default();
            for (k, v) in inner.as_object().unwrap() {
                flat.insert(k.clone(), v.clone());
            }
            Value::Object(flat)
        }
        _ => row.clone(),
    };

    // Heartbeats and non-access pushes (e.g. `eventType: "heartbeat"`,
    // `"AccessControllerEvent"` is the only family we take).
    if let Some(event_type) = json::s(&merged, &["eventType"]) {
        let t = event_type.to_ascii_lowercase();
        if !matches!(t.as_str(), "accesscontrollerevent" | "acsevent" | "") {
            return None;
        }
    }

    let major = json::i(&merged, &["major", "majorEventType", "mainEventType"]).map(|n| n as u32);
    let minor = json::i(&merged, &["minor", "subEventType"]).map(|n| n as u32);
    let serial = json::i(&merged, &["serialNo", "frontSerialNo", "serial"])
        .map(|n| n.max(0) as u64)
        .unwrap_or(0);

    let raw_time = json::s(&merged, &["time", "dateTime", "logTime"]).unwrap_or_default();
    let (occurred_at, device_time) = event_time(&raw_time, tz);

    // `currentVerifyMode: "invalid"` rows are noise.
    let verify_mode = json::s(&merged, &["currentVerifyMode", "verifyMode"]);
    if verify_mode.as_deref().map(str::to_ascii_lowercase).as_deref() == Some("invalid") {
        // Keep non-event rows out but do not drop a denied attempt the device
        // marked as a real event.
        if major == Some(5) && minor == Some(0) {
            return None;
        }
    }

    let kind = classify(major.unwrap_or(0), minor.unwrap_or(0), attendance_minors);
    let attendance_status = json::s(&merged, &["attendanceStatus"])
        .as_deref()
        .map(map_attendance_status);

    Some(TerminalEvent {
        serial,
        occurred_at,
        device_time,
        kind,
        device_user_id: non_empty(json::s(&merged, &["employeeNoString", "employeeNo", "userId"])),
        card_number: non_empty(json::s(&merged, &["cardNo", "cardNumber"])),
        verification: verify_mode.as_deref().map(map_verification),
        attendance_status,
        door: json::i(&merged, &["doorNo", "doorID"]).map(|n| n as u32),
        major,
        minor,
        source,
        raw: redact(row.clone()),
    })
}

/// The documented major/minor → [`EventKind`] table (module docs). The
/// `attendance_minors` quirk forces `AccessGranted` for model-specific codes.
fn classify(major: u32, minor: u32, attendance_minors: &[u32]) -> EventKind {
    if attendance_minors.contains(&minor) {
        return EventKind::AccessGranted;
    }
    match (major, minor) {
        // -- major 5: access events ------------------------------------------
        (5, 1 | 2 | 16 | 38 | 75) => EventKind::AccessGranted,
        (5, 3..=15) => EventKind::AccessDenied,
        (5, 39 | 76 | 104) => EventKind::AccessDenied,
        (5, 21) => EventKind::DoorOpened,
        (5, 22) => EventKind::DoorClosed,
        (5, 23 | 25) => EventKind::DoorHeldOpen,
        (5, 24) => EventKind::DoorForced,
        (5, 1024) => EventKind::RemoteDoorAction,
        (5, _) => EventKind::Other,

        // -- major 1: alarms --------------------------------------------------
        (1, 1028) => EventKind::DoorHeldOpen,
        (1, 1029) => EventKind::DoorForced,
        (1, 1034) => EventKind::Duress,
        (1, 1030..=1033 | 1035 | 1036 | 1039 | 1040) => EventKind::Tamper,
        (1, _) => EventKind::Other,

        // -- major 2: exceptions ----------------------------------------------
        (2, _) => EventKind::Fault,

        // -- major 3: operations ----------------------------------------------
        (3, 1024 | 1025) => EventKind::RemoteDoorAction,
        (3, _) => EventKind::Operation,

        _ => EventKind::Other,
    }
}

/// `currentVerifyMode` → [`Verification`].
fn map_verification(mode: &str) -> Verification {
    let m = mode.to_ascii_lowercase();
    if m.contains("face") {
        Verification::Face
    } else if m.contains("fp") {
        Verification::Fingerprint
    } else if m.contains("card") {
        Verification::Card
    } else if m.contains("pw") || m.contains("employeeno") {
        Verification::Pin
    } else {
        Verification::Other
    }
}

fn map_attendance_status(status: &str) -> AttendanceStatus {
    match status {
        "checkIn" => AttendanceStatus::CheckIn,
        "checkOut" => AttendanceStatus::CheckOut,
        "breakOut" => AttendanceStatus::BreakOut,
        "breakIn" => AttendanceStatus::BreakIn,
        "overtimeIn" => AttendanceStatus::OvertimeIn,
        "overtimeOut" => AttendanceStatus::OvertimeOut,
        _ => AttendanceStatus::Undefined,
    }
}

/// Map a Hikvision `userType` to [`UserType`].
pub fn map_user_type(value: &str) -> UserType {
    match value {
        "normal" => UserType::Normal,
        "visitor" => UserType::Visitor,
        "blackList" | "blockList" => UserType::Blocklist,
        _ => UserType::Other,
    }
}

/// Interpret the terminal's `time` field. Returns `(rfc3339, device_time)`:
/// `device_time` keeps the raw string only when it lacked an offset — the
/// naive wall clock we interpreted in the device timezone.
pub fn event_time(raw: &str, tz: &TimeZone) -> (String, Option<String>) {
    let raw = raw.trim();
    if raw.is_empty() {
        return (now_rfc3339(), None);
    }
    let normalized = raw.replace(' ', "T");

    // Offset-aware input (`…+05:00` / `…Z` / `…+0500`): keep the offset.
    if let Ok(ts) = normalized.parse::<jiff::Timestamp>() {
        let zone = trailing_offset(&normalized)
            .map(jiff::tz::TimeZone::fixed)
            .unwrap_or(TimeZone::UTC);
        return (ts.to_zoned_datetime(zone).strftime(RFC3339_FMT).to_string(), None);
    }
    if let Ok(zoned) = normalized.parse::<jiff::ZonedDateTime>() {
        return (zoned.strftime(RFC3339_FMT).to_string(), None);
    }
    // Naive wall clock: interpret in the configured device timezone.
    if let Ok(dt) = normalized.parse::<jiff::civil::DateTime>()
        && let Ok(zoned) = dt.to_zoned_datetime(tz.clone())
    {
        return (zoned.strftime(RFC3339_FMT).to_string(), Some(raw.to_string()));
    }
    (now_rfc3339(), Some(raw.to_string()))
}

pub const RFC3339_FMT: &str = "%Y-%m-%dT%H:%M:%S%:z";

/// Current time as RFC 3339 (UTC).
pub fn now_rfc3339() -> String {
    jiff::Timestamp::now()
        .to_zoned_datetime(TimeZone::UTC)
        .strftime(RFC3339_FMT)
        .to_string()
}

/// Now as `Zoned` in `tz` formatted for `localTime` writes.
pub fn now_in(tz: &TimeZone) -> String {
    jiff::Timestamp::now()
        .to_zoned_datetime(tz.clone())
        .strftime(RFC3339_FMT)
        .to_string()
}

/// The `Z`/`±HH:MM`/`±HHMM` tail of an RFC 3339 string, as an [`Offset`].
fn trailing_offset(value: &str) -> Option<jiff::tz::Offset> {
    let tail = value.trim_end();
    if tail.ends_with('Z') || tail.ends_with('z') {
        return Some(jiff::tz::Offset::UTC);
    }
    let bytes = tail.as_bytes();
    let n = bytes.len();
    let (idx, colon) = if n >= 6 && (bytes[n - 6] == b'+' || bytes[n - 6] == b'-') && bytes[n - 3] == b':' {
        (n - 6, true)
    } else if n >= 5
        && (bytes[n - 5] == b'+' || bytes[n - 5] == b'-')
        && bytes[n - 4..].iter().all(|b| b.is_ascii_digit())
    {
        (n - 5, false)
    } else {
        return None;
    };
    let sign: i32 = if bytes[idx] == b'-' { -1 } else { 1 };
    let hours: i32 = tail[idx + 1..idx + 3].parse().ok()?;
    let minutes: i32 = if colon {
        tail[idx + 4..idx + 6].parse().ok()?
    } else {
        tail[idx + 3..idx + 5].parse().ok()?
    };
    jiff::tz::Offset::from_seconds(sign * (hours * 3600 + minutes * 60)).ok()
}

/// Fields that must never leave the terminal: biometric material and secrets.
const SENSITIVE_KEYS: &[&str] = &[
    "fingerdata",
    "fingerprintdata",
    "facedata",
    "faceimage",
    "picturedata",
    "password",
];

fn redact(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(k, _)| !SENSITIVE_KEYS.contains(&k.to_ascii_lowercase().as_str()))
                .map(|(k, v)| (k, redact(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(redact).collect()),
        other => other,
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fingerprint_pass_maps_to_access_granted() {
        let tz = TimeZone::get("Asia/Karachi").unwrap();
        let event = normalize(
            &json!({
                "serialNo": 512, "time": "2026-12-17T08:01:02",
                "major": 5, "minor": 38,
                "employeeNoString": "42", "currentVerifyMode": "fpOrCard",
                "attendanceStatus": "checkIn", "doorNo": 1
            }),
            &tz,
            EventSource::Poll,
            &[38],
        )
        .unwrap();
        assert_eq!(event.kind, EventKind::AccessGranted);
        assert_eq!(event.verification, Some(Verification::Fingerprint));
        assert_eq!(event.attendance_status, Some(AttendanceStatus::CheckIn));
        assert_eq!(event.occurred_at, "2026-12-17T08:01:02+05:00");
        assert_eq!(event.device_time.as_deref(), Some("2026-12-17T08:01:02"));
    }

    #[test]
    fn denied_and_door_and_operation_codes() {
        let tz = TimeZone::get("Asia/Karachi").unwrap();
        let at = |major: u32, minor: u32| {
            normalize(
                &json!({"serialNo": 1, "time": "2026-12-17T08:00:00+05:00", "major": major, "minor": minor}),
                &tz,
                EventSource::Poll,
                &[38],
            )
            .unwrap()
            .kind
        };
        assert_eq!(at(5, 9), EventKind::AccessDenied);
        assert_eq!(at(5, 39), EventKind::AccessDenied);
        assert_eq!(at(5, 21), EventKind::DoorOpened);
        assert_eq!(at(5, 24), EventKind::DoorForced);
        assert_eq!(at(1, 1034), EventKind::Duress);
        assert_eq!(at(3, 112), EventKind::Operation);
        assert_eq!(at(2, 1031), EventKind::Fault);
        assert_eq!(at(5, 9999), EventKind::Other);
        assert_eq!(at(5, 1), EventKind::AccessGranted);
    }

    #[test]
    fn offset_times_are_kept_and_naive_use_device_zone() {
        let tz = TimeZone::get("Asia/Karachi").unwrap();
        // CST-5 on the terminal means UTC+5 — the raw already has its offset.
        let (with_offset, raw) = event_time("2026-12-07T09:57:55+05:00", &tz);
        assert_eq!(with_offset, "2026-12-07T09:57:55+05:00");
        assert!(raw.is_none());

        let (naive, raw) = event_time("2026-12-07T09:57:55", &tz);
        assert_eq!(naive, "2026-12-07T09:57:55+05:00");
        assert_eq!(raw.as_deref(), Some("2026-12-07T09:57:55"));
    }

    #[test]
    fn pushed_alert_unwraps_access_controller_event() {
        let tz = TimeZone::get("Asia/Karachi").unwrap();
        let alert = json!({
            "ipAddress": "192.168.100.15", "eventType": "AccessControllerEvent",
            "eventState": "active",
            "AccessControllerEvent": {
                "deviceName": "Main", "majorEventType": 5, "subEventType": 38,
                "serialNo": 999, "time": "2026-12-17T08:03:00",
                "employeeNoString": "7", "currentVerifyMode": "fp",
                "attendanceStatus": "checkIn", "doorNo": 1
            }
        });
        let event = normalize(&alert, &tz, EventSource::Push, &[38]).unwrap();
        assert_eq!(event.serial, 999);
        assert_eq!(event.kind, EventKind::AccessGranted);
        assert_eq!(event.source, EventSource::Push);
    }

    #[test]
    fn heartbeats_and_other_types_are_dropped() {
        let tz = TimeZone::get("Asia/Karachi").unwrap();
        let heartbeat = json!({"eventType": "heartbeat"});
        assert!(normalize(&heartbeat, &tz, EventSource::Push, &[38]).is_none());
    }
}
